# Garbage collection (phase 1 local volumes, phase 2 remote objects)

This page describes how `lunix-gc` reclaims space on a local volume: what it
keeps, when it deletes, the two files it writes and the settings it reads.
The section [Remote objects](#remote-objects-phase-2) adds what changes when
the volume has a bucket. The
design is DESIGN §11 and plan M17; the byte layouts of the envelopes are in
[on-disk-formats.md §16](on-disk-formats.md#16-gc-files-gcpass-and-stategccondemned-freeze-item-15).

## Where it runs

Every call of the collector runs under the engine's coordinator mutex,
between cuts, with the in-memory map equal to the tip's root and no dirty
leaf; that mutex makes each caller the single caller. The background calls
are the coordinator's own: one budgeted `step` after every commit (C10), on
every idle tick, and after a commit that failed before it changed the map (no
space for the cut above all, so a full volume can still free what its
condemned objects hold): one rule, the step runs whenever the map is the
tip's. Moves of a call that failed, and a cut the collector asks for
(`GcProgress::cut_wanted`), reach the next cut whichever path called it.
A step does small units of work until its budget (`gc_step_budget_ms`, default
50 ms) is spent, so a step never runs for longer than one unit past the
budget. While the pass in progress has work a step can do now (it is not idle,
not waiting out its grace, and not compaction at its rate cap) the background
thread ticks every 10 ms instead of every 100 ms, and after each cut the
collector steps on for up to a third of that cut's time, at most 1 s
(`gc_share`): under writes that keep the coordinator cutting it gets about a
quarter of it, and the next cut waits that long. Under writes, pending
compaction moves cut at most once a second while a pass is busy (on an idle
volume at once). A dry run is one call
and holds the coordinator for a whole mark. The space ladder's urgent pass is
**stepped** (below, "The space ladder"): budgeted calls with the coordinator
released between them; only the synchronous urgent pass of a commit that failed
for space (`space_short`) still holds it for a whole mark.

A pass runs when the
previous one ended at least 30 s ago and something may have changed: a new
tip, different pins, or condemned objects waiting after a pass that changed
something. A pass that changed nothing (its only lines are deferrals that wait
for a FULL) is not repeated until the tip or the pins change; the pins are
then looked at once per interval, not at every tick. A pass abandoned on an
error, or one that deferred for the store or the rollback floor, is retried
one interval later (a deferral for the store or the floor writes no evidence).

**The daemon's schedule is pipelined** (`GcConfig::daemon`, milestone gcrate; the
order inside a pass is mark, condemn, delete, compact).
A scheduled pass does not wait out the grace in the middle of the pass: its
one mark is the recheck of every listed object whose grace ended before the
mark began (the urgent pass's rule, with the full grace): after condemning
what is newly dead it deletes those, then compacts. Objects whose grace still runs
are left alone without an evidence line. A pass that changed something is
followed by the next after 5 s (`busy_interval`) instead of 30 s, and a grace
that ends starts a pass without waiting for a new tip or the 30 s. "Changed
something" means reclaim work: a segment condemned, deleted or compacted, or
64 MiB freed; the commit objects and map packs every cut leaves dead do not
count, so a lightly written volume keeps the 30 s pace. Whatever the pace, a
pass follows the last one at the earliest after three times that pass's mark
time, so marking a large map takes at most about a quarter of the coordinator
(deletes and compaction are not capped: they are the reclaim). After an abandoned pass the next waits 30 s.
`condemned_pending` in `lunix gc --status` is normally non-zero under this
schedule: it holds about one grace's worth of dead objects waiting for it,
which is not a backlog (a backlog shows as a store that keeps growing, or as
`condemned_pending` growing from pass to pass). A dead
object therefore waits one grace plus at most two pass periods; in the M17
sequence (every pass waits out its grace, then 30 s) it waits up to two graces
plus 30 s plus two passes, and under sustained overwrite the store holds that
many seconds of writes. A pass asked for (`lunix gc NAME`, `request_pass`)
still runs the whole sequence: condemn, grace, recheck, delete. The
collector's default (`GcConfig::default`, which the tests and the offline
`fsck --repair --gc` use) is the whole sequence for every pass.

**Recheck-only passes** (`gc_fast_recheck`, on by default since 2026-11-27, with the short segment grace; `GcConfig::fast_recheck` itself is `None` in the library and the daemon sets it).
While the engine reports pressure (the gate paces or holds writes; the engine
tells the collector before every call, `Collector::set_pressure`) and a listed
object's grace has ended, a third kind of pass does not wait for the regular
schedule: `gc_fast_recheck_delay_ms` (1 s) after the end of that grace, and
not before one times the previous pass's mark time has passed since the end
of the previous pass (the duty cap), it runs mark, condemn, delete and ends.
**This counts the delay from the end of the grace only, not from the end of the
previous pass; the design note (c5-recheck-design 1.2) and the simulator count
it from the end of the previous pass too.** Where the delay's job, batching
grace ends, was done by a pass that was running, a second delay would only add
to the wait (a regular pass under pressure compacts for seconds). The delete
rule is the pipelined pass's, unchanged: only objects whose grace ended before
this pass's mark began are deleted (`recheck_verdict`), and it still condemns
what its mark finds dead. It does no compaction. It does not move the regular
schedule: the regular triggers (new tip, changed pins, grace end) are measured
from the end of the last regular pass and from the last regular mark, a
recheck-only pass leaves them alone, and a regular pass never follows the last
**regular** pass closer than three times its mark (recheck-only passes do not count: counted from
their end, with their own cap of one times the mark, they starved the regular pass and its compaction in
the B2 run of 2026-11-29 and the volume filled). A regular pass that is due wins over a
recheck-only one. When pressure shortens the grace (the floor), the objects
whose shorter grace has ended count at once, whatever the time of the last mark
(which judged them with the longer one). After an abandoned pass recheck-only
passes wait for a regular one. A requested pass is always the whole sequence.
The duty cap of the recheck-only pass is **one times** the last mark (B2, 2026-11-29: it
was three times, which with a mark of 1.67 s or more made it as slow as the regular
gap and left condemned segments past their 2 s grace idle for 169 s at the limit while
the mark took 50 s); the regular pass keeps three times. One times still caps the
marking at about half of the coordinator while writes are paced. `lunix gc
--status` shows the pass kinds, the segments and bytes the recheck-only passes
freed, and the recheck lag (time from the end of the grace the verdict used,
and not before the grace last changed, to the delete), for all passes and for
the recheck-only ones. The `gc pass done` line carries `kind`, `mark_ms` and the
pass's own `lag_count`, `lag_mean_ms` and `lag_max_ms`.

**Reference table** (`gc_condemn_on_cut = "off" | "shadow" | "on"`, `on` by
default since 2026-11-28; `EngineConfig::gc_condemn_on_cut`). `shadow` keeps and checks the
table and counts what it would offer; `on` also offers it (below). The engine keeps a memory-only count of
the map entries per segment, by hint: every map transaction of a cut (the
destage, and the compaction re-hints) goes through a wrapper (`RefMap`) that
predicts the count changes, checks the prediction against the transaction's
report and feeds the table (`SegRefs`). A count that reaches zero in a cut `k`
makes the segment *ready* when the tip is at least `k + 2 x (retain_last - 1)`
(the collector's `keep_floor` rule: no retained FULL names it any more). The
table is never persisted and is not a judge. One switch: opening the engine
with the mode on makes the collector count (`Collector::set_tip_refs`). Every
mark counts the entries of its tip root by hint (`Liveness::tip_refs`) and the
engine compares that with the table as it stood when the mark pinned its roots
(one `Collector::take_mark_report` per call: the mark that began and still
runs, and the marks that finished, each with whether it began in the same call); a
difference is counted in
`drift_segments`, logged and repaired (`counts - snapshot + mark`: what changed
since the mark began is kept). The table keeps no copy of its counts for a
mark: it records the net change per segment since the mark began and two
order-independent weighted sums of the counts. A mark that finds the sums of
its count list equal to those at its start is a match decided in one pass over
the mark's list, without touching the table (0.4 ms at 128,000 segments, 3 ms
at 1,000,000; the mark start costs nothing). Any difference in the sums takes
the exact path: one comparison over every segment, then the repair (13 ms at
128,000, 290 ms at 1,000,000), under the coordinator mutex. The first mark after
a start (the base) has nothing to compare (the table is `rebuilding`): it only
does the repair pass, once per attach. Release builds also run the exact
comparison every 128th rebase (0.1 ms per mark on average at 128,000 segments,
2.3 ms at 1,000,000, at one mark a second) and at the rebase after an
un-condemned proposal or a missed segment, so a collision of the sums cannot
hide a wrong table for long. The sums are not a
judge (a table that is wrong makes wrong proposals, which the collector's
rejects and the recheck catch); debug builds run the exact comparison at every
rebase and assert that the two agree. A table starts `rebuilding` (deltas from an
unknown base) and the first mark is its base, so a restart needs no walk. A
map transaction whose report differs from the prediction, or that could not be
predicted, makes the table `drifted` (zeros dropped, nothing offered); a mark
that began before the failure does **not** repair it (its snapshot is older):
the table becomes `ready` again only by a mark that began after it. The same
holds while `rebuilding`.

In shadow mode nothing is condemned, listed or deleted because of the table.
At each collector step, inside the collector call (the map is at the tip), the
segments it would offer (at most 64, not named by a pending compaction
re-hint) are counted and remembered, with whether the collector was between
passes at the offer (a proposal is only taken then). **No segment is offered
while a pin exists** (`pin_blocked` counts the steps that had something ready):
the table knows the tip only, and a pin is a root it cannot see; the segments
keep waiting and are offered when the pins are gone (a pin made after an offer
is a root of the recheck, which un-condemns what it reaches). Each mark that began at
or after the offer judges them against its own newly dead segments
(`MarkFinished::condemned`): *confirmed* (with the **lead**: the time between the
offer meeting an idle collector and the mark's condemn, i.e. how much earlier
the grace would have started; without a lead when a pass was running until the
mark condemned it), or not condemned because the segment is *live by id* (a
chunk id in it lives there although no entry hints at it: the only class that
becomes a wrong proposal, saved by the recheck), *kept* for another reason, or
*listed* already; or *revived* by a new entry before any mark judged it.
Before any of these, an offered segment that a retained root other than the
tip still names (an older retained FULL or a pin; the mark collects the
segments hinted at by the leaves it walks for those roots, `Liveness::older_refs`)
is counted as *named by a retained root* (`shadow_unconfirmed_named`). That is
the lag rule broken, not a design limit: **it is 0 while a pin has existed for
more than a second** (nothing is offered while one exists; the engine reads
the pins through a cache of one second, so an offer made in the second after a
pin appeared is recorded in `shadow` mode, where the collector does not reject
it, and can raise the count; in mode `on` the collector rejects it), and
anything else is a bug in the table that blocks the active stage. In mode `on` the `shadow_*` figures are not kept
(nothing is offered to `judge`); the witness there is `proposal_named` (below). It is a lower bound (a root
retired between the offer and the mark is not seen); the engine proptests check
it exactly, with a ground-truth walk of every retained root at each offer.
Segments a mark condemns that the table did not offer are *early by the mark*
(the table knew the zero, the lag, the cap or a mark in a call without an
offer came first) or *missed* (not known to the table: never had an entry,
compaction with stale hints). Recall is `confirmed / (confirmed + early +
missed)` over marks that began with a `ready` table, by segment count and by
bytes (the sizes of the segments: `shadow_confirmed_bytes`,
`shadow_early_bytes`, `shadow_missed_bytes`; compaction outputs and tail
segments are not full size, and those are the ones the table misses or sees
late). The gain in bytes is `shadow_lead_byte_ms`: for each confirmed offer
with a lead, the segment's size times its lead in milliseconds.
Also recorded: the wait of an offer made during a pass for the first idle
moment, the time from attach to the first ready segment (`first_ready_ms`) and
to the first mark that condemned (`first_mark_condemn_ms`). `lunix gc --status`
prints them (`refs table`, `refs shadow`, `refs bytes`, `refs lead`, `refs timing`). The
table costs one map read per chunk of a cut; the figures are in the report.

**Condemn on cut, mode `on`** (`Collector::propose_dead`). As `shadow`, and the
segments the table finds ready are handed to the collector in the same call,
right before its step. The offer is a hint with no authority. The collector
takes it only when it is **between passes** (a proposal is never mixed into a
running pass; otherwise it answers "not now" and the engine offers again at
the next step, `proposals_deferred`) and has loaded its list. It rejects the
whole offer while a pin exists (`proposal_rejected_pins`); rejects a segment
whose `since` is above the lowest `chain_floor` of a retained FULL (the
authoritative form of the lag rule: `proposal_rejected_early`, **always 0**:
the engine's arithmetic is only a filter), and one that is gone, named by a
retained commit, above the high-water mark, an unnamed compaction output or
listed already (`proposal_rejected_kept`); and takes at most `propose_max`
(64) and what the list has room for (`proposal_rejected_room`; those are left
to the marks). What it accepts is condemned in the order of every condemn:
the list is written and synced (`gc.propose.before_list_write` before it,
then `gc.condemn.after_list_write`), the index flags are set in one durable
update (`index.after_condemn_flag`, then `gc.propose.after_flags`), and the
grace of each starts. Nothing here deletes, nothing is a pass (`passes`,
the schedules and `last_end` do not move), and **the recheck stays the only
judge of a delete**: the recheck-only or regular pass whose mark began after
the grace ended deletes a proposed segment under `recheck_verdict` unchanged,
or un-condemns it when a root of that mark reaches it (a table that is wrong
costs one list write and one grace: `proposal_uncondemned`, and a log line
with the reason). A table can be wrong without a bug: it counts hints, the
mark counts the index's current copy of each chunk id, and they differ after
compaction. **A long-lived snapshot or pin disables condemn-on-cut for the volume**: no offer
is made while any pin exists (the table knows the tip only), so the segments
keep waiting and the marks do all the condemning, as with the mode off. The
pins file is read by the engine at most once a second (and not at all while the
collector is busy); the collector reads it again for every offer it takes.

A proposal looks
each segment it may take up by id (`SegmentStore::size`, one `stat` of the
sealed file) after the cheap rejects, at most `propose_max` per call; it never
lists the segment directory. The shadow judgement's lists (`MarkCondemned`
`live`, `listed` and `named`) are built only in mode `shadow`
(`Collector::set_shadow_judge`).

The consumed offer leaves the table; the table's count of the
time from a count reaching zero to the consumption is `condemn_lag`.
`first_proposal_ms` and `first_proposal_delete_ms` (from attach) time the
first segment condemned by a proposal and the first one deleted.

The condemn lines of proposals (`condemn`, reason `unreferenced`: the same
vocabulary as a mark's) are **carried** and written first into the evidence
object of the next pass, whatever its kind: one object per proposal would turn
the 1 024 kept objects over in minutes. A crash loses the carried lines of a
grace that was still running; so does a pass abandoned on an error whose
evidence object cannot be written (the lines it took are lost with it); the
list file still has `condemned_at` and the `delete` line is written by the pass
that deletes. `lunix gc --status` prints
the counters (`proposals`) and `refs timing`.

Instruments for the gate that measures the mode (nothing here changes a
decision): the collector logs, uncoalesced, every change of the pressure level
it is told (`gc: the engine's pressure level changed`, field `raised`) and of
the grace in force (`gc: the grace in force changed`, `from_ms`, `to_ms`) at
its first call after the change (the engine's own throttle lines are merged
within 5 s); `first_proposal_ms` and `first_proposal_delete_ms` (above);
`proposal_rejected_early` (must be 0); `proposal_named` (must be 0: a proposed
segment a later mark found named by a retained root other than the tip, the
lag-rule witness of mode `on`; a pin made after the proposal can raise it);
`propose_errors` (must be 0; a failed call drops its segments from the table's
queue, the marks find them, and the once-only warning says how many);
`mark_condemned_segments` and `mark_condemned_bytes` (the marks' side of the
proposals' share of the condemned bytes); `propose_calls`, `propose_us_sum` and
`propose_us_max` (real time of a call under the coordinator mutex; one listing
of the segment directory per tip, dropped at every delete); one INFO line per
offer taken (`refs: an offer was taken`, with the median and maximum of the
time since each count reached zero) and one per proposed segment deleted (with
its size and recheck lag), from which medians are computed; `proposals_deferred`
is a count of calls (one per step of a busy collector), not of segments; and
the cumulative cut counters of the
write path (`write_path.cuts`, `cut_bytes_sum`, `cut_us_sum`: cuts that
drained journal bytes, their bytes and their time, C1 to C9, and
`cut_map_ns_sum` and `cut_chunks_sum`: the map transactions' time and the
chunks of all cuts, so that `map_ns` per chunk can be told apart), from which the
cut time per journal byte is exact over any window by the difference of two
status reads.

The daemon reaches the collector in three ways (the engine's `GcControl`; the
calling thread runs the collector under the coordinator mutex):

- **`lunix gc NAME`** (`Gc`) asks for a pass now (due or not) and steps it to
  its end. Between two steps it releases the coordinator and pauses (5 ms, or
  100 ms in the grace or when compaction is at its rate cap), so cuts, a
  quiesce and the ladder get in. It returns once a pass that started after
  the call ended: when the collector was idle, the next pass to end (the
  requested one, or an urgent pass); when a pass was in progress (its view
  predates the call), the one after it (a fresh pass the ladder starts, which clears the
  request as an urgent pass did, or the ladder's abort of a whole pass in its grace, counts as that pass; the
  ladder finishing a pass in progress does not clear the request: the requested pass follows it). The answer covers **every pass that ended
  while the call waited**: the counts summed, `bytes_freed` and
  `segments_compacted` from the collector's counters, `pass` the newest
  evidence number. A call that finds a pass waiting out its grace therefore
  reports what that pass deleted too. It takes at least the grace and is not
  cut off by the daemon's `call_timeout`; the client's `--timeout` (default
  600 s) still applies. When the client hangs up, the daemon stops waiting for
  it within a second and the pass goes on in the daemon. One such call per
  volume runs at a time; a second answers `Busy`.
  Other answers: `Invalid` when the volume is not attached; `Busy` when the
  volume is detached or quiesced meanwhile, or when the map stays ahead of the
  tip for 50 steps; `Refused` when the collector dropped the pass four times
  (errors, see the log). After a quiesce no collector call starts (requested,
  urgent or background step). A detach waits for the call (and for a running
  compact step) to let go of the engine, so the engine's threads are stopped
  and `LOCK` is free when the detach answers, **except** when such a call is
  still running after 30 s (a collector unit stuck in I/O): the detach then
  answers with a warning in the log and `LOCK` is released only when that
  call ends. **`--dry-run`** is one call that marks and reports what a pass
  would condemn, delete and compact, changing nothing.
- **`lunix gc NAME --status`** (`GcStatus`) reads the status the collector
  published after its last call, without waiting for the coordinator or the
  engine. A volume that is not attached is idle, with empty counters.
- **The space ladder's compact step** is the stepped urgent pass (below,
  "The space ladder"): the gate
  runs it on its ladder thread when a reservation does not fit, and asks
  again each second while requests wait for space (ADR-32). That path has a
  back-off of its own: not sooner than 2 s after the end of the last urgent
  pass (either kind), doubling up to 60 s while ladder passes free nothing,
  at most the floor grace after one that condemned something (the short
  segment grace plus 1 s unless `gc_pressure_grace_ms` is 0), back to 2 s
  after one that freed bytes or when a write is admitted again; a successful
  commit does not reset it. Within the pause the step frees nothing and
  returns at once, and the ladder thread then waits 100 ms before its next
  run. The gate's deadlines never wait for it: they run on its timer thread,
  which also asks the ladder each second while the volume is latched full. A commit that
  fails for space at any step (a destage `NoSpace` from a full host file
  system, an index run that cannot be written) runs it too, from the
  coordinator, at least 2 s after the end of the last urgent pass (either
  kind). The pause doubles, up to 60 s, while those passes free nothing; it
  is at most the floor grace after a pass that condemned something, and back
  to 2 s after a successful commit or a pass that freed bytes.
  Compaction re-hints are applied only after a cut's destage succeeded, so a
  cut that fails for space leaves the map at the tip and GC can run. They
  share the map's dirty-leaf cap with the cut: they are applied in leaf order,
  as many leaves as fit (at most `max_leaves_per_cut`, halved on `MapFull`),
  and the rest wait; moves that wait for want of room trigger a cut on their
  own only once per commit interval.

## The space ladder: the stepped urgent pass (ADR-32, ADR-33 W8)

The ladder's compact step used to be one synchronous urgent pass: a fresh mark under
the coordinator mutex for its whole length. At 48 GiB with 16 KiB chunks that mark took
50 s, and a write parked in the gate waited exactly that long (B2, 2026-11-29: 50.6 s of a
60 s `full_timeout`), with no cut, tick or discard handling meanwhile.
`Collector::expedite` (`Inner::run_urgent`) replaces it: the engine calls the collector in
budgeted slices (the step budget in force, 200 ms under pressure) and releases the coordinator
between them (5 ms), until the call is over. Per pass in progress:

| pass in progress | `expedite` does |
|---|---|
| none | starts a recheck-only pass (mark, condemn, delete, end; no compaction) now, whatever the duty gap |
| pipelined or recheck-only, marking or rechecking | keeps it when the objects whose grace ended before its mark began cover `want` (decided from memory: grace starts, the mark's start, the listed sizes); else aborts it and starts the fresh pass (one mark instead of two) |
| pipelined or recheck-only, condemning or deleting | finishes it; a pending `run_pass` request is not cleared (its mark predates the request) |
| whole (a request, or `pipeline` off in the library), marking, condemning, grace | aborts it and starts the fresh pass: a whole pass in its grace frees nothing for up to the grace |
| whole, rechecking or deleting | as for a pipelined pass |
| compacting or finishing | no delete is left in it: left to the background steps; the next ladder run starts the fresh pass |
| `pipeline` off | the synchronous urgent pass, one call |

A call stops where the pass leaves its delete phase (no compaction bytes are moved by the ladder) or at the pass's end;
it deletes everything eligible, not only `want`; it never chains the end of an old mark with a fresh one. **The urgent path deletes with the mark in
progress only the objects whose grace ended before that mark began; the others wait**: it is the pipelined pass, stepped
by another caller, with the same `recheck_verdict` against the mark's start, never the time of the verdict. The ladder's back-off
(2 s, doubling to 60 s while ladder passes free nothing) applies between calls that ran a pass; a call that found the pass
in its compaction does nothing and does not count.

**The bound.** With M the mark time and g the short segment grace: the old urgent pass cost M when something was past its
grace, else 2M + g. The stepped call costs the rest of the mark in progress (at most M) when that mark can delete enough,
else M for a fresh pass, and 2M + g + the ladder pause when nothing is past its grace yet (the first pass only condemns).
It does not bound a stop under `full_timeout` by itself: that rests on M, which is why the mark reads each footer once and the index once per pass
and the recheck-only pass's duty cap is one times the mark. `space_short` (a commit that failed for space and needs
an answer) keeps the synchronous urgent pass, which now deletes **everything eligible** once its mark is paid for (it used
to stop at `want`).

### The batched index lookup (B2, `ChunkIndex::get_many`)

A mark resolves each map entry against the chunk index: the footer of the hinted segment gives the entry's chunk id, the index gives its **current copy**.
Measured at 70 M entries (1 TiB of 16 KiB chunks, `bench/phase1/gc/MARKSCALE.md`) the per-batch lookup cost 165-189 s: each batch of 64 K ids spread over the whole id space read about a third of the index
(1.2 TB moved for a 3.4 GB index), and a random layout read the footers about once per entry (a footer cache of 256 MiB covers a tenth of 68 000 segments). **The mark now resolves in id order** (P2):
the walk buffers the entries **by segment**; a **footer pass** reads each segment's footer once, in segment order (the next 32 together, in parallel), gets the id at `(off, clen)` (unchanged: the id must match the entry's prefix, else the entry is a **stale hint**, below) and moves the entry to an **id bucket** (first bits of the id); a **lookup pass** takes `resolve_batch` entries at a time (default 16 384) from the buckets in id order, sorts them, removes duplicate ids and asks the index
once: `get_many(ids)` with **strictly ascending** ids (any other input is `Invalid`). A slice is contiguous in the id space, so each run is read once per pass front to back (3.4 GB for 70 M ids, not 1.2 TB); `LsmIndex::get_many` asks the kernel to read the
slice's range of every run ahead (`posix_fadvise(WILLNEED)`, at most 4 MiB per run) before it searches them. An entry whose index copy is not its hint (a relocation the map has not seen: older retained FULLs and pins, an older duplicate) is **confirmed
against the footer of the copy's segment in a confirm pass in segment order**, with the outcome of the per-entry `decide`; it is never skipped. `resolve_batch` 0 keeps the per-entry path (footer cache, `get` per id, leaf order): the oracle of the tests.
`LsmIndex::get_many` takes **one read guard** (the memtable probe, the runs, `dropped` and `condemned` are one instant of the index), then searches the runs newest to oldest
over the ids still unresolved, with the order of `get` exactly (the first run that holds an id decides; a hit in a dropped segment answers `None` and does not go older),
**Bloom grouping and the merge (B2):** the ids of one block (they ascend) are probed in the run's bloom filter only while the group is at most 4 ids (`BLOOM_PROBES_PER_BLOCK`: a probe costs about a quarter of reading, checking and searching a block; the constant was set from the perf profile of the r1x1 mark, not tuned further, so provisional); a block whose ids the filter all rejects is not read, a larger group is read without a probe, and the block is searched by one merge pass with an eight-byte compare. The answers equal `get`'s, with one stated difference: a damaged block that holds an id the filter would reject fails `get_many` (fail closed) where `get` answers `None`.
reading each run in coalesced windows (blocks within 32 of each other, at most 256 blocks, one `pread`; only blocks that hold a needed id are checked, a damaged block fails the call).
**The contract is equality with `get`, in both directions**: a missing answer is conservative for the mark (`live(hint)`, `unindexed`), but a wrong **older** answer is not (the extent a
map entry hints would not be marked live), so the tests aim at that (mutants: skip the newest or a middle run, an older run overriding a newer answer, a dropped hit falling through,
the memtable ignored, a block boundary off by one, a short window, a torn snapshot).
**Cross-step invariant:** while a mark holds buffered entries no segment is deleted, no index entry is retired or relocated (deletes and compaction are later phases of the same
pass, a proposal is refused during a pass, an abort drops the mark with its buffers); what a cut does meanwhile (new ids, a new copy of an id, runs persisted and merged) is what a per-entry `get`
can meet as well: each slice is one `get_many` snapshot. The index is now read after the walk, up to a mark's length after the entry was buffered; a newer copy of an id can only make the answer a newer copy, which is
confirmed against its footer (an unsealed copy fails the confirm: `live(hint)` and `unindexed`), as before. **The snapshot of the `Finish` stage is taken after the last buffered entry is resolved** (`begin_finish`
refuses, and `finish` fails the mark, when entries are still buffered or a segment got its first live extent after the snapshot: that segment would be judged dead); `Hold` runs after it. Tests: `tests/mutate.rs` changes the
index between every two units (new copies sealed and unsealed, condemned flags, persists with merges), and mutants of the finish order, of a slice border and of the confirm pass must fail the tests.
**Memory.** The entry buffers (refs by segment 56 bytes, id buckets 56 bytes, confirm records 72 bytes) are lists of blocks that grow from 2 to 64 records, so a list that holds one record costs 112 bytes (a random layout puts a few entries of a walk unit into each of 68 000 segments),
counted in one process counter against `mark_mem_bytes` (`gc_mark_mem_mb`, default **1024 MiB**, at least 16, `unbounded` an explicit choice). **The bound is divided by the marks that exist** (volumes marking at the same time): a mark holds at most its share, walks on while it is under it whatever the others hold, and drains when it is over,
so one volume's buffers never make another drain after every unit. At its share the mark drains what it holds (footer pass, lookup pass, confirm pass) and walks on; each drain costs one more pass over the index (about 1 s warm at 70 M ids), so a 70 M entry
mark (4.2 GiB unbounded) takes 5 drains at the default. The bound is a trigger, not a refusal: a mark that holds nothing always walks on, and a unit may pass it by what it produces
(a walk unit: its records, 56 bytes each, and a first block of 112 bytes per segment it touches, so about 7 MiB plus up to 7 MiB on a random layout; a lookup slice about 1 MiB of confirm records). Beyond the bound a marking volume also holds its working set (the unit's entries, one slice: about 20 MiB), the footer cache (32 MiB floor,
used by `Hold`, stale hints and the confirm pass; no longer sized from the listing) and the live set the mark returns (24 bytes per live extent: 1.6 GiB at 70 M). `Mark::heap_bytes` counts the buffers. A block that cannot be allocated is not buffered: that entry is resolved at once on the per-entry path (best effort: the lists and maps around the block still abort on exhaustion).
`gc_index_cross_check` (default off) compares every batched answer with `get` for the same id in the same unit and fails the mark on a difference (`index_mismatch`); it is on in
the tests (over a real `LsmIndex` built from the oracle's entries, with stale older copies in the oldest run) and was on in the measurement cells.
**Stale hints (P2, stalehint).** A hint whose segment is gone (or whose footer lacks the id) used to cost one `get_by_prefix` each: a prefix scan of the whole index (every key of the memtable's hash table, then a seek and a block read in each run), 1.6 ms, so 903 K stale hints
took 1 440 s (`sh3`, `bench/phase1/gc/MARKSCALE.md`). The footer pass now buffers them by prefix (`StaleRec`, 64 bytes, counted blocks, same buckets as the ids) and a **stale pass** (after the lookup pass, before the confirm pass) takes slices in prefix order,
sized like a lookup slice (whole prefix buckets cut to 4 MiB of planned index reads, at most `resolve_batch` and 8 192 hints), with one `ChunkIndex::get_by_prefixes(prefixes)` per slice: prefixes of one length, **strictly ascending** (`Invalid` otherwise), and the answer for each equals `get_by_prefix` exactly
(the default implementation is that loop). `LsmIndex` takes one read guard, walks the memtable once (a bit filter, then a binary search), reads each run block once for all the prefixes that land in it, and resolves the candidate ids with the machinery of `get_many` (the newest copy only, a dropped segment is no candidate).
A hint with one candidate (the id's current copy, nearly all) becomes a confirm record flagged `stale`, confirmed in the segment-ordered confirm pass (one footer read per segment, parallel); none: unresolved (the hinted segment is kept when it exists); several (a prefix collision): decided in the stale pass within the unit's points.
The decision (`stale_copy`, `stale_unresolved`) is shared with the per-entry `stale()` (`resolve_batch` 0, the oracle). The mark does not re-hint the map (it never writes it); `get_by_prefixes` is the lookup a later re-hint pass would use. In the cross-check mode every slice's answer is compared with `get_by_prefix`.
**Order and the orphan cap.** The entries are decided in id order, not leaf order. `finish_segment` sorts by `(off, clen, ci)` and keeps the lowest `ci`, so the live set does not depend on the order. Which ids land in `orphan_ids` and which copies in `orphan_overflow`
when the cap of 65 536 is exceeded does depend on arrival order, so `orphan_holds` of a pass over the cap can differ between the two paths; both hold every dead segment for the overflow, both are safe (the tests compare those cases by that predicate).
**Units.** Every unit is bounded by work done: a lookup slice is at most `resolve_batch` ids and is cut by **planned index bytes**: it is whole id buckets (each is an equal part of the key space) from the cursor, as many as keep `min(index bytes x key range, ids x 33 blocks)` within 4 MiB (the first term is what the runs hold in that range, the second what an id can pull when it is alone in its blocks: a read window bridges 32 blocks); one bucket that is alone over the bound or over `resolve_batch` is sorted and cut by key range, its tail goes back into the bucket. The bound holds whatever the number of buckets, the order the ids arrived in or how sparse the pass is: a slice of arrival-order ids out of a few buckets once spanned the whole key space and read the whole index in one unit (a churned index of 1 000 bytes per live id gives slices of about 4 000 ids). The planned bytes are those of the **live** runs (the manifest's, `ChunkIndex::runs`), not of the files in the index directory (runs a merge replaced stay there until the delete phase). A slice also reads at least one block of every live run, so the index keeps its runs bounded. Every merge window is a **newest suffix** of the runs (the merged run has the newest id, and the FULL commit lists the run ids ascending: a window in the middle fails every cut at C6, durably; a manifest whose ids do not ascend is merged whole by the next persist, and a merge that would not be a newest suffix is refused). The window is the oldest run of more than `max_runs_per_level` adjacent runs of one level and everything after it; when persists straddle a level border no such window forms, and then, only when the runs outnumber `max_runs_per_level` times the levels in use, the newest suffix of more than `max_runs_per_level` runs of level at most `l`, for the lowest `l` that has one (without that trigger the larger runs are rewritten at every persist: the index build of the 70 M bench took 478 s instead of 109 s). Before, the B2 cell reached 2 256 runs: every unit read about 13.5 MiB for 4 MiB planned, 3.3 GB per mark for an index of 0.75 GB, a stale slice at most 8 192 hints, cut like a lookup slice by planned bytes (a hint reads a block of every live run: its sparse cost is the run count times 4 KiB), a footer or confirm unit 16 384 work points or 30 ms (a record 1, a round of 32 footer reads 8 192, a single footer read 400, an unbuffered entry or a stale hint that could not be buffered 1 000), a walk unit `leaves_per_unit` (256) leaves; `max_unit_ms` in the mark's cost line is the longest.

### The mark's cost and its counters

`lunix gc --status` prints `marks` (and the JSON `mark` object): per mark and cumulative, the units and the time in each stage
(init, nodes, leaves, finish, hold), the footers read from the store, the cache hits and the time in the loads, the cache's
cap and peak, `index.get` calls and time, prefixes looked up for stale hints (`get_by_prefixes`) and time. The daemon log carries the same per
mark (`gc mark cost`) and the ladder's own run (`gc: the space ladder ran an urgent pass`: want, freed, calls, time taken, pause).
**The footer cache** of the per-entry path (`resolve_batch` 0) is sized at the start of each mark from its listing: the sum over the segments of
`(size / chunk size + 1)` extents of 40 bytes, between `footer_cache_bytes` (32 MiB) and `footer_cache_cap_bytes`
(32 MiB in the library, 256 MiB in `GcConfig::daemon`); the batched mark keeps it at `footer_cache_bytes`. The bound on the mark's footer memory is therefore
**per attached volume, during a mark, up to the cap** (256 MiB in the daemon; the compactor's own cache of
`footer_cache_bytes` is not held at the same time, `Mark::finish` clears the mark's). A store of 16 KiB chunks needs
about 41 KiB per 16 MiB segment, so 256 MiB covers about 6 000 segments (100 GiB); beyond the cap the cache reloads
the oldest again, and the counters show it (`footer_loads` above the segment count).

## GC under write pressure (ADR-32)

The engine reads the space gate's state at every coordinator tick and hands
the collector more while writes are slowed or held. No collector interface
changes: `GcBudget` and `GcParams` are built per step; the collector is also
told the level (`Collector::set_pressure`, a defaulted method): raised or urgent
lets it run recheck-only passes (above).

| gate state | step budget | compaction rate | grace | passes |
|---|---|---|---|---|
| `open` | `gc_step_budget_ms` (50 ms), `gc_rate` bytes | `gc_rate` | `gc_grace_ms` (60 s) | the pipelined schedule |
| `slowdown` (paced) | 4 x (200 ms, 4 x the bytes) | `gc_rate x gc_pressure_rate_factor` (4 x) | the floor: 10 s plus twice `read_timeout` (30 s), never longer than `gc_grace_ms`; **segments**: `gc_pressure_grace_ms` (2 s by default; below) | the same, always busy; recheck-only passes with `gc_fast_recheck` |
| `stop`, `full` | as `slowdown` | uncapped | the floor (segments: as `slowdown`) | and the ladder's urgent pass, with its back-off |

- The pressure rises at once and ends with a hold: the engine returns to the
  normal figures after the gate has been `open` for 5 s (`lunix status` shows
  `gc_pressure`: `normal`, `raised`, `urgent`).
- The floor grace is the urgent pass's rule, argued safe below ("Why a stale
  mark is safe"): the recheck's roots are pinned after the flag and the
  grace, and the floor covers in-flight cuts, destage and reads. The
  pipelined pass compares the grace it is handed at verdict time with the same
  monotonic clock that stamped the condemn, so a grace shortened between the
  two only moves the delete earlier by what the floor allows. The default
  `gc_grace_ms` (60 s) is not changed.
- **A short grace for segments** (`gc_pressure_grace_ms`, a `lunixd.toml`
  key; ADR-32 amendment of 2026-11-26, FREEZE rule change F3). On by
  default since 2026-11-27: 2 000 ms; 0 turns it off, else 2 000 ..= 10 000 ms. While the pressure is raised or urgent,
  the grace of a condemned **segment** is that value (never longer than the
  grace in force), counted from the segment's own flag on the collector's
  monotonic clock, instead of the floor. Segments listed before the pressure
  began are covered at its onset, each from its own flag (the same
  shrink-at-onset the floor's 60 s to 30 s already has, with a smaller number);
  a restart starts every grace again. Map packs, index runs and commit
  objects keep the grace in force (the floor under pressure), as does every
  delete without pressure, a pass on request (`lunix gc NAME`, which waits
  the grace in force, the floor under pressure, in its grace
  phase) and `fsck --repair --gc`. The recheck is
  the only judge of a delete, unchanged (a mark pinned after the flag and
  the grace finds the segment unreferenced, unnamed, at or below the mark and
  past the delete-time index invariant), and the evidence reason is the
  existing `unreferenced after grace and recheck`. The urgent pass judges
  segments with the short grace too, and the ladder's back-off after a pass
  that condemned something is at most the short grace plus 1 s.
  The collector gets it through the defaulted
  `Collector::set_segment_grace(Option<Duration>)`, called with
  `set_pressure` before every call and `Some` only while the pressure is
  raised or urgent; the collector refuses it without pressure and raises a
  value below its own minimum (`GcConfig::segment_grace_min`, 2 s). It is not
  a `GcParams` field: the settings validation still refuses a grace below the
  floor. `gc_fast_recheck` is on by default for it: without it the next mark
  waits for the regular schedule (`busy_interval` or three marks), so the
  daemon logs a warning at attach when fast recheck is turned off by hand.
  - *Why it is safe:* no reader of a segment depends on the time between
    condemn and delete any more. A cut, destage, a dedup confirmation,
    compaction and the mark run under the coordinator mutex with the
    deletes, and the collector needs the map at the tip. A guest read looks
    its block up again when its extent is gone or fails authentication (the
    revalidating read, up to 16 times) and counts an authentication failure
    only for the entry the map still names. A reader that already has the
    file open reads the unlinked file: a delete is `unlink`, a sealed
    segment is never modified in place (nothing punches a segment; adding
    that needs its own design with revalidation in every reader first), and
    the descriptor cache does not keep a file deleted while it was being
    opened. Object ids are never reused, so a hint names one extent for ever.
    A map leaf read (a map pack, not a segment) is not covered by this, which
    is why packs keep the floor.
  - *Not enforced:* `read_timeout_ms` is not enforced anywhere. It sets the
    floor of the grace and nothing else: it no longer bounds how long a
    reader may hold a segment's hint under pressure, and a read that outlives
    the short grace is not failed, it retries with the block's new entry.
  - *Figures (`lunix gc --status`, not on disk):* `segment_grace_ms` (the
    short grace of segments in force, 0 when none is: the key off or no
    pressure), `pgrace_deletes` and `pgrace_bytes` (segments
    deleted, and their bytes, while their flag was younger than the floor at
    the start of the mark that judged them: the deletes only the short grace
    allowed), `pgrace_min_wait_ms` (the least flag-to-mark-start time over
    those, never below the key), `pgrace_uncondemned` (the same test for a
    recheck that un-condemned). The log line `gc: the grace in force
    changed` carries `segment_from_ms` and `segment_to_ms` too. The engine's
    status adds `read_retry_max` and `read_retry_hist` (read parts by the
    retries they needed: 1, 2, 3-4, 5-8, 9 or more (at most 16); not checkpoint slots, like
    the ages) and `read_stale_age_min_ms` and `read_stale_age_max_ms`: how long
    a read part held its hint (the engine's monotonic clock, since the part
    took the entry from the map) when its extent was gone and the block's
    entry had changed; they are not checkpoint slots (a restart clears
    them), and the minimum must not be below the short grace in force when
    the segment went (0 and 0 without a sample).
  - *The destage base read (`read_base`) and its errors.* A partial overwrite
    reads its base chunk from the map entry it took at the start of the cut
    and does not look the block up again; its only recovery is the index
    (candidates by id prefix, each confirmed by full id and tag). Which
    error means what, and what the cut does:

    | error of the base read | meaning | today | if the entry could change under the cut |
    |---|---|---|---|
    | `NotFound`, `Corrupt` (hint outside the segment) | segment gone or moved, or damaged | index fallback, else the cut fails `Permanent` (nothing applied, no auth count) | retry through the map only if the entry changed, once |
    | `Auth` | wrong tag or id at the hint | index fallback, else `Permanent`; counted in `extent_auth_failures` at once | retry only if the entry changed, and count only for the entry the map still names (as C7) |
    | `Io`, `Busy` and the rest | host failure | propagate (`Transient` or `Stop`) | unchanged, never retried |

    The retry is **not implemented, because it cannot be reached**: a base
    entry comes from the map at the tip, a segment the tip names is live in
    every mark, and no collector call overlaps a cut (the coordinator mutex;
    `precheck` needs the map at the tip). It becomes reachable only if GC (a
    delete, a compaction re-hint or a punch) may run during a cut (the second
    collector thread of candidate G4, or deletes off the coordinator). That
    change must then add the retry above with these conditions: only on an
    observed change of the map entry (an unchanged entry is tamper and stays
    fatal and counted), the retried bytes verified in full against the new
    entry's prefix and tag, a hole or a failed lookup keeps the original error
    (never zeros), and a test pair that flips an extent under an unchanged entry
    and must fail. The ignored test
    `a_move_racing_the_base_read_is_found_through_the_map_when_the_index_lags`
    (`lunix-destage/tests/base_revalidate.rs`) is the case to turn on then.
  - *Alarms:* `read_revalidate_exhausted > 0`; `extent_auth_failures > 0`
    with no injected damage; `read_stale_age_min_ms` below the grace;
    `pgrace_min_wait_ms` below the key; any guest `EIO`.
  - Tests: `lunix-gc` `tests/pgrace.rs` (the rule at its boundaries, the
    scope with a negative control for packs and commits, the onset with a
    negative control for a clock that starts at the onset, the urgent pass,
    the counters, a restart) and the oracle and crash matrices with the short
    grace on; `lunix-engine/tests/pressure.rs` (the value handed per state);
    `lunix-engine/tests/revalidate.rs` (the property test of the five
    properties P1-P5 over a real collector, and `no_collector_call_overlaps_a_cut_
    under_the_short_grace`: a cut parked at its destage base read holds the
    coordinator and a collector step waits for it; the base read does not
    revalidate through the map, so that ordering (no collector call overlaps a
    cut, `precheck` needs the map at the tip) is what keeps a delete from
    failing a cut); `lunixd/tests/stack_pgrace.rs` (the reader-racing-delete
    stress on the real stack, every codec, the 16- and 32-byte id prefixes);
    the `pgrace` arm of `lunixd/tests/stack_gc_kill.rs`. Both use the store's
    read hook (`lunix_store::ReadHook`, behind the `crashpoints` feature): a
    guest read can wait between its map lookup and the segment open and
    between the open and the read, so that a delete falls into the window
    (without it no read outlasts a grace on a local store and C7 never fires).
- A cut may wait one unit past a 200 ms step instead of a 50 ms one: writes
  are being delayed already, and this is the trade the urgent pass makes for a
  whole mark.
- `gc_pressure_rate_factor` (1 ..= 64) is a `lunixd.toml` key. The budget's
  multiple is fixed at 4.
- Tests: `lunix-engine/tests/pressure.rs` (the exact figures per state and the
  5 s hold), `lunixd/tests/stack_throttle.rs` (the slow-GC cell: garbage is
  deleted inside a run shorter than the configured grace, only possible with
  the floor grace).

## What is kept

**Roots** are pinned when a mark starts:

- GC's **retained set**: every FULL from the lowest `chain_floor` any
  retained FULL records up to the tip (N24, lead decision of 2026-11-14).
  With `retain_last` = 2 the engine retains the tip and its predecessor and
  sets `chain_floor` to the older one; the predecessor's own `chain_floor` is
  one commit lower, so GC keeps three FULLs. An offline `fsck --repair
  --truncate-tip` then leaves a complete volume: both roots of the
  predecessor are readable and every object they name exists. GC reads the
  FULLs below the tip's `chain_floor` from the commit store (the view
  carries only the engine's window); a missing one ends that walk (after a
  truncation the floor commit's own floor may be gone), one that exists but
  does not open stops the mark;
- the commits that snapshot, reader and hold pins name. In phase 1 these
  directories are empty, but they are read on every pass, and a pin that
  cannot be read stops the pass.

An object is **live** when a root reaches it:

| object | live when |
|---|---|
| segment | it holds the live copy of a chunk some root references (below) |
| map pack | it stores a node of some root (a full node walk of every root) |
| index run | the index manifest names it |
| commit | `commit_seq >=` the lowest `chain_floor` any retained FULL records (GC's retained set), or a pin names it, or it is in the rollback-floor window (below) |

**The live copy of a chunk.** A leaf entry resolves through its hint when the
hint's segment exists and its authenticated footer holds, at exactly that
offset and length, a chunk id that starts with the entry's id prefix;
otherwise through the index by prefix (a stale hint, left behind when
compaction moved the chunk). The live copy is the index's current copy of
that id, confirmed against the footer of its segment; an older duplicate is
dead. When the index has no usable entry, the hinted extent is the live copy.
Volumes with `id_len = 0` keep the hinted extent of every entry (hint-only
liveness) and never compact, since a stale hint could not be resolved.

**Per-segment live bytes** are the sum of `clen` of the live copies in the
segment. The live-copy set is a sorted vector of 24 bytes per live extent
(the hint plus one chunk number that reaches it); a pass holds one at a time.

Besides liveness, these are never condemned:

- an object whose id is above the tip's **high-water mark** (the highest id
  any retained commit names): an open segment, sealed but uncommitted
  output or an orphan the open-time sweep will remove;
- an object a FULL of GC's **current** retained set names (`new_segments`,
  `map_packs`, `index_packs`, the root's pack);
- a compaction output whose moves the engine has not yet named in a FULL.
  The collector keeps that set itself and clears an output when a FULL
  names it (it reads every FULL committed since its last step).

**The rollback-floor window** (ADR-31, maintainer decision of 2026-11-13).
While `state/pins` records a rollback floor, no commit object with
`commit_seq >= max_commit_seq` of the floor is condemned, also below
`chain_floor`: an attach whose tip is above the floor walks the chain back to
the floor and refuses the volume (`ForkUnverifiable`) when a link is missing.
The floor is not part of the per-step view; the collector reads it from the
volume directory it was built with. If `state/pins` cannot be read, no commit
object is deleted in that pass. These commits are kept as chain links only:
their map roots are not roots, so their data may go.

## Deleting: condemn, grace, recheck, delete

1. **Condemn.** The dead objects of the mark are added to the condemned list
   (`state/gc/condemned`, written atomically), then all its segments are
   flagged in the index in one durable update (`mark_condemned_all`: one
   manifest swap however many), after which dedup never returns them. The
   grace of each object starts when the flags are set.
2. **Grace.** `gc_grace_ms` (default 60 s) on the collector's monotonic clock.
   It covers in-flight cuts, destage and reads of map packs, index runs and
   commit objects; it may not be shorter than 10 s plus twice
   `read_timeout_ms` (30 s with the defaults), and a shorter setting is
   refused. Under pressure the grace in force is the floor, and with
   `gc_pressure_grace_ms` (2 s by default) the grace of a **segment** is that value instead
   (see "GC under write pressure"): the time no longer protects any reader of
   a segment. An object read back from the list after a restart starts its
   grace again.
3. **Recheck.** A new mark from roots pinned after the grace. Each listed
   object is then decided in its own unit, against the facts of that step: an
   object the mark finds referenced (or named by a retained commit, above the
   high-water mark, or an unnamed output) is un-condemned: it leaves the list in
   memory, and at the end of the step the flags of all the segments so
   un-condemned are cleared in one index update and the list is stored once (the
   flags first: a crash in between leaves a live segment listed and unflagged,
   which the next pass's `reconcile` flags again with a fresh grace and the next
   recheck un-condemns again).
4. **Delete.** Unlink and directory `fsync` in the store, the ledger
   `release` of the bytes freed. The index follow-up of the deleted segments
   is queued and made in one durable update (`retire_segments`: the entries
   dropped and the flags cleared by the same manifest swap) at the end of the
   delete phase, at the end of the step that deleted them, or when 256 are
   queued: **a segment's flag is never cleared
   while index entries may still point into it.** A failed call, an abandoned
   pass or a crash leaves the objects listed or flagged; the next pass finds
   them gone, drops their entries, clears the flags, and releases the listed
   size if the earlier call may have deleted it. The index update runs after the step's time check, so a step that deletes may overrun its budget by one manifest swap. A segment that stale hints point into is deleted only
   while the live copy of every id they resolve to is in a segment a durable
   FULL has named (the delete-time index invariant): at or below the highest
   id named by a FULL that has a successor FULL (the collector reads each new
   commit once) and not an unnamed compaction output; otherwise it stays
   condemned for a later pass. **The tip's own names never count**: a copy
   only the tip names would go with the tip at `fsck --repair --truncate-tip`
   (the mount sweep deletes what the new chain does not name above its mark),
   so a compaction source is deleted one commit after the FULL that names its
   output (M17.B review B-1). On an idle volume the collector asks the
   engine for that cut (`GcProgress::cut_wanted`, one empty FULL), so the
   source goes at the next pass instead of being deferred at every pass
   (M17.B stack review S-1), and only when a cut helps: the blocking copy is
   in an unnamed output or named by the tip (re-review M-1).

   **Orphan copies.** An entry whose hinted segment is gone (a pinned or old
   retained root after the segment was compacted and deleted) reads its chunk
   through the index, and no segment's `deps` carries that dependency. The mark
   records the copy's segment (`orphan_deps`); when it is *pending* (above the
   highest named id, or an unnamed output), the mark reads the footers of the
   dead segments and records, for each one that holds the chunk id of a
   pending copy, the copy's segment (`orphan_holds`). Only such a segment
   waits, with the reason `an orphan copy of an id it holds is not durable yet
   (the hinted segment is gone)`, and it asks for a cut under the same rule
   (a cut helps; otherwise the reason ends `a cut does not help` and the engine
   is not asked). Every other dead segment is deleted as usual, so a pinned
   volume with an unnamed output never stalls the space ladder, and on a full
   host the urgent pass still frees the unrelated segments that make the cut
   possible (`stack_gc_ladder`). A dead segment whose footer cannot be read is
   held for every pending copy (the mark does not fail for it). Cost: one
   footer read per dead segment per mark, only while some orphan copy is
   pending. `fsck --repair --gc` cannot cut: a segment held by a pending copy
   is not deleted there (the loop ends when a pass frees nothing). The
   counters in `lunix gc --status` (`durability holds`): `orphan_deferrals` (delete
   verdicts the orphan rule deferred, counted per verdict, so a segment that
   waits for several passes counts in each), `segment_delete_verdicts` (its
   denominator: segment verdicts that ended in a delete or in a deferral for a
   copy that is not durable), `cuts_requested`, and the cost of the `Hold`
   stage: `hold_marks` (marks that ran it), `hold_footers` (footers it read) and
   `hold_footer_errors` (footers it could not read: the segment is held for every
   pending copy, and a warning names it; **must be 0**, it is the only sign that
   the conservative branch is what keeps a segment). Reading the ratio
   `orphan_deferrals / segment_delete_verdicts`: it grows with the pass rate
   while a copy is pending, so it has no fixed threshold on a volume with a
   pin, a restart or an old retained root (the oracles' random histories,
   which have all three, measured 1 to 9 % of the verdicts); on a volume with
   none of them (the T6 cells) it is expected to be near 0, and a non-zero
   count there is a finding. The mark keeps at most 65 536 pending ids; past that
   the copies of the others hold every dead segment (bounded memory, the old
   global behaviour).

   This rule is exact only while the engine
   persists the index entries of a named segment before its naming FULL
   leaves the retained window (spec gap N13). Commit objects go through
   `CommitStore::delete` with the durable tip's `chain_floor`; GC itself keeps
   them down to the lowest `chain_floor` of a retained FULL, together with
   everything those FULLs reach, so that `fsck --repair --truncate-tip`
   leaves a complete volume (N24). The truncation itself deletes the commit
   files below the new tip's `chain_floor` that would join the set only under
   the new tip (they were outside it under the old one and may be half
   collected), refuses when a root of the new chain resolves into an
   object only the dropped tip names, and rebuilds the index for the
   previous commit before it sets the tip aside: GC moved the entries of
   relocated ids into the output the next open sweeps. A crash or an error
   between the two leaves the old tip, and its mount's catch-up adds the
   entries of the segments only that tip names; a rebuild that fails refuses
   the truncation.

The **synchronous urgent pass** (`Collector::urgent`; `space_short`, a commit that failed for space, and the ladder when `pipeline` is off) marks, deletes the
condemned objects whose grace has run for the floor (10 s plus twice
`read_timeout`; for a segment the short grace under pressure unless
`gc_pressure_grace_ms` is 0), with that mark as their recheck, condemns what is newly dead,
and compacts if still short. It never deletes without a recheck. When it stops
on an error after it freed bytes, it reports the bytes freed (and writes its
evidence) rather than an error.

### Why a stale mark is safe

Mark, condemn and recheck are separate steps with cuts between them, so the
mark a condemn uses may predate a cut that added a reference (a dedup hit on a
segment that was not yet condemned).

1. A mark walks exactly the root set pinned at its start, and only objects
   listed at that moment are candidates.
2. Condemn skips any object a currently retained commit names.
3. After an object is condemned no new reference to it can arise: dedup skips
   condemned segments, compaction writes new segments, and re-hints only
   point at compaction output. A recheck whose roots are pinned after the
   condemn therefore finds every reference: any later root derives from a
   pinned one and adds no reference to a condemned object.
4. If the roots change during the recheck walk, the walk is still sufficient
   for the same reason.

## Compaction

Candidates are segments with live bytes, a live fraction `live / file size`
below `gc_live_threshold` (default 0.5), and an output at least 1 KiB smaller
than the source (the output holds the live payload plus 128 bytes per extent
and 512 bytes per segment of container overhead): a small segment whose dead
bytes are mostly overhead would be rewritten into an output as large at every
pass, and is left alone. Candidates are also at or below the high-water mark,
not condemned, not an unnamed output, and not introduced by the tip FULL
(younger than one commit interval). With `u = live / file size` they are
ranked by LFS cost-benefit `(1 - u) · age / (1 + u)`, where `age` is the tip's high-water
mark minus the segment id, best first; up to 1 GiB of live bytes per pass
(256 MiB under the daemon's schedule), **and never more than the store's
headroom allows** (below).

Live extents are copied in chunk-number order (LBA locality). Each is read,
opened with its full chunk id and re-sealed through the extent codec, which
draws a fresh salt; the chunk id does not change. One output segment is open
at a time. After the output is sealed, the index is told (`relocate`, which
keeps the entry in memory until a durable commit names the output) and the
moves are handed to the engine, which re-hints the map at its next cut and
names the output in that FULL. Pending moves are a cut trigger even on an
idle volume. These cuts, and the one the collector asks for before a source
can go, are ordinary FULLs: on an idle volume they consume the retained
window, so the retained FULLs may soon all be GC cuts of the same data (M17.B
stack review M-5). Compaction reads at most `gc_rate` bytes per second
(default 64 MiB/s) plus one step's allowance, and at most that allowance per
step: the daemon allows one second of `gc_rate` per step (so a pass may read up
to 64 MiB ahead of the rate), and the step's time budget bounds it; a `gc_rate`
of 0 compacts nothing.

The source segments become dead once the index's current copies are in the
output; the next pass condemns them.

**The headroom cap (B2).** The output of a compaction is charged with
`reserve_headroom`, which never waits, so a pass that starts more compaction than
the store has room for takes `used` over the limit; the sources free that space only
after two marks (the first condemns them, the second, which must begin after their
grace, deletes them), and with a mark of 30 s that is longer than `full_timeout`:
the writers that park meanwhile get `ENOSPC` (the newF16 xfs cell: a pass moved
269 MB with 190-230 MiB of headroom). Compaction therefore starts at most
`min(compact_per_pass, headroom - reserve)` live bytes, where `headroom = limit -
used` at the moment the compaction starts (after the pass's deletes) and

    reserve = ingest_rate x 2 x last_mark + one segment

(`ingest_rate`: the gate's 10 s average of admitted bytes per second; `last_mark`:
the longer of the last finished and the running pass's mark; one segment: the
largest segment of the mark's listing; bounded by the throttle's soft mark when
the band is on, so a burst's rate cannot stop compaction for ever). A source that
would take the total over the cap is skipped (a smaller one after it may still fit);
when the cap is under one segment no compaction starts in that pass (an `info` line
`gc: compaction skipped` or `gc: compaction limited by the headroom` says so). The
sources stay candidates: they move when a delete frees space. The synchronous
urgent pass (`space_short`: a commit failed for space) is **not** capped: something
is already stuck, its output is what the reserved region is for, and a store at its
limit whose garbage sits in partly-live segments can free space in no other way
(the ladder's stepped pass never compacts). A gate that knows no limit (the offline dry
run of `lunix-fsck`) caps nothing. **Delete eligibility is untouched**: the condemn
rule, the grace, the recheck's "the mark began after the grace ended" and
`segment_deletable` do not read the cap; only how much compaction a pass starts
changes. `full_timeout` is not raised.

**A stopped store compacts anyway.** When the cap would skip but the gate has a write parked, is stopped or is latched full, nothing is left to protect: only compaction frees what partly-live segments hold. The pass then compacts, bounded by what is free in the reserved region (limit + region - used, less one segment), as the urgent pass's output is. Delete eligibility is untouched (test `a_store_at_its_limit_with_only_partly_live_garbage_gets_room_back`).

**What the cap does not solve.** It keeps a pass from starting compaction the
store cannot hold, but a store that sits at its limit with its garbage in
partly-live segments gets no compaction from a regular pass until deletes of dead
segments free the room, and the stepped ladder never compacts: while the gate
is open such a store depends on the marks (condemn, then delete) being short;
once a write is parked the regular pass compacts (above). Measured on the newF16
xfs cell (marks of 28-42 s): the cap held the first compaction to 164 MB of
a 490 MB headroom, later passes skipped it (headroom under the reserve, 682
candidates), and one of two runs with the recheck cap 1 x still had a 60 s wait
and ENOSPC (B2 design, section 12).

Only the index's current copy of an id is moved, and a segment holding a live
extent that no confirmed index entry names is no candidate (it could not be
relocated and would be picked every pass). An extent that does not open
(`Auth`, `Corrupt`, `Unsupported`) is skipped, reported with a `skip` line,
and its segment is never picked again by the process. Any other compaction
error ends compaction for that pass; the pass still finishes. Live extents are
queued 65 536 at a time (plus at most one segment's), so the compactor's
scratch is bounded.

## Settings (`volume.json`)

| key | default | meaning |
|---|---|---|
| `retain_last` | 2 | FULL commits kept as roots; the engine derives `chain_floor` from it |
| `gc_grace_ms` | 60 000 | grace between condemn and delete; at least `10 000 + 2 × read_timeout_ms` |
| `read_timeout_ms` | 10 000 | the bound a read is expected to stay within; **not enforced**. It sets the grace floor (10 s plus twice this) that map packs, index runs and commit objects keep, and that segments keep only when `gc_pressure_grace_ms` is 0 (it defaults to 2 000, which shortens theirs under pressure) |
| `gc_rate` | 67 108 864 | compaction bytes per second |
| `gc_live_threshold` | 0.5 | compact segments whose live fraction is below this |
| `gc_step_budget_ms` | 50 | time one step may spend |

Not in `volume.json` (`GcConfig` in the code): the segment grace under
pressure (`gc_pressure_grace_ms`, a `lunixd.toml` key, 2 000 ms by default), the pipelined schedule (the
daemon's), 30 s between passes and 5 s after a pass that did reclaim work, 1 GiB of
live bytes compacted per pass (256 MiB for the daemon), a root walked in at most 64 leaf batches of at
least 16 leaves, 32 MiB of decoded footers cached (`footer_cache_bytes`; the compactor holds a cache of that size, so a compaction loads each source's footer about once; the mark sizes its own from its listing up to `footer_cache_cap_bytes`, 256 MiB in the daemon).

## `state/gc/condemned`, body version 1

Local only, never uploaded, replaced atomically. It is a hint: an unknown
version, a bad CRC or any decode error means the list is lost; the collector
then adopts the segments the index still flags (with a fresh grace) and
re-marks everything else. Integers are little endian.

| field | offset | width | encoding | notes |
|---|---|---|---|---|
| `count` | 0 | 4 | u32 | at most 10 737 418 entries (the 256 MiB body cap) |
| entries | 4 | 25 × `count` | | strictly ascending by (`kind`, `id`); nothing after the last |

Each entry:

| field | offset | width | encoding | notes |
|---|---|---|---|---|
| `kind` | 0 | 1 | u8 | 1 segment, 2 map pack, 3 index run, 4 commit |
| `id` | 1 | 8 | u64 | object id (kinds 1-3, never 0) or `commit_seq` (kind 4) |
| `condemned_at` | 9 | 8 | u64 | ms since the epoch; informational, the grace runs on the monotonic clock |
| `bytes` | 17 | 8 | u64 | size when condemned |

## The lost-list marker and the clearing pass (M17 A2)

A DELETE of an earlier life may have landed for an object that is still local
and referenced, with the record of it gone: the condemned list that held it
does not decode, or is absent on a volume that has had a backend tenure, or was
replaced over an unusable one. Two empty local-only files keep that knowledge
(on-disk-formats.md section 16):

- `state/gc/tenure`: the volume has had a backend tenure. The remote collector
  writes it, durably and after writing the list file if there was none,
  before it hands the first object to the reaper (a failure stops the admit).
  A fresh import or a volume that never had a backend has none: its absent list
  is nothing.
- `state/gc/lost`: the list of an earlier life is lost. `Engine::open` writes it
  **first**, before the recovery, the condemned flags and the dedup floor;
  `store_condemned` writes it before it replaces an unusable file, so no caller
  (a pass, offline gc, a repair) can overwrite an invalid list and lose the
  knowledge. A list or a marker that cannot be read fails the open (it is read
  neither as lost nor as not lost).

While the marker stands (`status` `gc list lost`):

- the **dedup floor** refuses every hit into a segment of an earlier epoch,
  vouched or not, on the complete-index path and on the lazy one (a lazy index
  no longer refuses the open). The open refuses when the lease epoch is not
  strictly above every id epoch the directory holds. The floor stops a **new**
  reference to an old segment by content (dedup). It does not stop every
  reference: a pin or a retained FULL still names the old segments it always
  named, and a new map root can keep pointing at a pack an older FULL names.
  Those references rest on the repair rule and the clearing pass below (an
  entry that stays listed until a HEAD, a repair, or the compare proves the
  object on the bucket), not on the floor. Compaction outputs and new data go to
  segments of the tenure's own epoch. Packs stay local and the compare covers
  them; "a map pack is never found by content" is a property of the current
  code, not of the floor;
- no evictor starts (`status` `eviction` says the list cannot be trusted);
- every object with a local file is distrusted, so a FULL that names one puts it
  back;
- every collector entry goes through the HEAD of the repair rule, none is
  dropped blind;
- a graceful detach answers `not_durable` (exit 12) and does not release the
  lease.

The remote driver runs the **clearing pass** (the same compare as `gc
--bucket-compare`) while the marker stands. The pause between two passes
starts at `attach_poll`, doubles per pass that clears nothing, and is **capped
at 300 s** (the cap of every retry of the remote driver). Before the
not-before time the next pass is the one just after it. The pause starts over
(back to `attach_poll`) when a collector pass unlists an entry and when a
compare is asked for (`gc --bucket-compare`). It needs no index and no mark. Every local sealed object (segment, map
pack, index run) must be accounted for: on the bucket at the local size in one
**complete** LIST of `segments/`, `map/` and `index/`; or of this tenure's own
epoch (the publisher uploads it); or covered by a standing list entry (the
collector owns it **and** the LIST or a HEAD shows it on the bucket at the local
size; an entry that covers an object the bucket lacks is a claim, not proof: it
blocks the clear and the collector resolves it, since it HEADs every entry
while the marker stands); or named only by a commit above the published tip
(awaiting first publication); or put back by the publisher and confirmed. A
LIST absence is confirmed by a HEAD first. A repair the publisher reports done
for an object this pass's own HEAD found absent is never counted in that pass:
it is asked again under a new generation and the next pass's LIST or HEAD is the
proof. A compare ask for an object that is no longer missing (listed since, on
the bucket now) is withdrawn. A segment or pack the bucket lacks is asked of
the publisher (its whole-file check, a create-only PUT, a HEAD); one with no
usable local copy is `lost`: publication stops with `ReferencedObjectLost` and
the marker stays. An index run the bucket lacks waits for the FULL that names it
again. Nothing is repaired or cleared before the not-before time (process start
plus the remote grace floor); an incomplete LIST (an error, a stop) clears
nothing. With everything accounted and no repair pending the marker is removed
(`gc.lost.before_clear`, `gc.lost.after_clear`); the evictor does not start at
the clear but at the next attach: a reattach after the clear restores eviction
(until then the local store only grows: availability, not safety). A compare
that finds objects missing while no marker stands (an out-of-band loss) writes
the marker.

A listed entry the bucket lacks is the collector's to resolve: its own passes
(the entry is on its condemned list) head and repair it, and the clearing pass
clears after them. `lunix gc NAME` asks for a pass at once, and a detach that
answers `not_durable` says to attach again and run it. The bound for a listed
entry is therefore a count of collector passes (each one pass interval apart, 30 s by default, 5 s when busy:
one to settle and condemn-check, one to HEAD after the settle time plus F, one
to confirm the repair and unlist, F being the shared remote grace floor), then
at most one clearing pause, which is short because an unlist restarts it, and
never above the 300 s cap. A volume that sat blocked for a day clears within
those passes of the repair landing plus 300 s at most, not after a pause that
grew with the day. Every retained commit is read and decoded on each compare
(the above-tip set): a commit that does not decode fails the compare
(fail-closed; the marker stands). A DELTA's refs are references, not
introductions, so they never mark an object as awaiting publication. An index
run the bucket lacks is not helped that way: it waits for a FULL that names it,
and no pass cuts one, so on a volume with no further cut the marker stands.

## `gc/<pass:016x>`: the evidence object

One sealed, create-only object per pass that condemned, un-condemned,
deleted or compacted anything, or deferred for the grace; a pass that found
nothing, or only deferred for a FULL, the store or the rollback floor, writes
none, and its number is used by the
next. **Local bound:** the volume keeps the newest 1 024 objects; writing a
new one deletes the oldest beyond that, at most 16 per pass
(`GcStateStore::delete_evidence`). Under the daemon's pipelined schedule a
busy volume writes one object every few seconds (with `gc_fast_recheck`, one
for each recheck-only pass that did something too), so the newest 1 024 cover
about one to two hours of a sustained overwrite (a day or more when the
volume is quiet), and an object's `condemn` lines and the `delete` lines of
the same objects are in different evidence objects (a grace apart).
Evidence objects are not in the ledger; the bound keeps them under 1 024 x
48 MiB at worst, in practice a few KiB each. `pass` is one above the highest
`gc/` object present. The body is the frozen opaque body with `ver` = 1 and
`bytes` = the pass's lines (the carried `condemn` lines of proposals first), written once at pass end (and once per urgent
pass). A pass abandoned on an error (not a crash) writes what it has, best
effort, so the record of deletes already made is not lost. A crash before the
write loses only that pass's evidence. Phase 2 uploads the objects verbatim.

Each line is one JSON object, keys in this order, no spaces:

```
{"time":1700000000000,"action":"delete","kind":"segment","id":"000000000000002a","bytes":1048768,"reason":"unreferenced after grace and recheck"}
```

| key | value |
|---|---|
| `time` | ms since the epoch |
| `action` | `condemn`, `uncondemn`, `defer`, `delete` (also for an object found already gone: reason `already gone`), `compact` (a source segment; `bytes` = its live bytes), `output` (a compaction output; `bytes` = its size), `skip` (a source with an extent that does not open), `truncated` (see below) |
| `kind` | `segment`, `pack`, `run`, `commit` (`pass` for `truncated`) |
| `id` | 16 lowercase hex digits: the object id, or the `commit_seq` |
| `bytes` | as above; for `delete` the bytes freed (0 when the file was already gone) |
| `reason` | a fixed phrase: `unreferenced`, `referenced at recheck`, `named by a retained commit`, `above the high-water mark`, `grace not over`, `rollback floor unreadable`, `live copies of its ids are not durable yet`, `an orphan copy of an id it holds is not durable yet (the hinted segment is gone)` (both with a `; a cut does not help` form), ... |

Lines beyond 48 MiB are counted, not kept; a last `truncated` line gives the
count in `bytes`.

## Crash points and recovery

| point | after it |
|---|---|
| `gc.mark.end` | the mark is complete (nothing durable yet) |
| `gc.urgent.after_mark` | the urgent pass's mark is complete (nothing durable yet; one name per call site) |
| `gc.condemn.after_list_write` | the list is durable, the index flags may be missing: they are set again (with a fresh grace) when the list is loaded (also reached through a proposal) |
| `gc.propose.before_list_write` | a proposal, filtered: nothing written yet |
| `gc.propose.after_list_write` | a proposal: the list is durable, the index flags are not (the state `gc.condemn.after_list_write` also names for a mark): the same recovery |
| `gc.propose.after_flags` | a proposal: the list and the index flags are durable, the graces had not started: they start when the list is loaded |
| `gc.recheck.before_delete` | a recheck-only pass: its condemn units are done, nothing deleted by this pass yet (the deletes hit the `gc.delete.*` points) |
| `gc.delete.before_unlink` | nothing deleted |
| `gc.delete.after_unlink` | the file is gone (the store unlinks and fsyncs the directory in one call); the index may still hold entries of this segment and of the segments unlinked since the last index update (those of one step, up to 256): `catch_up` drops them at open, a later pass removes the list entry |
| `gc.delete.after_dirsync` | the ledger is updated and the object's index follow-up is queued (see `gc.delete.after_unlink`); the list still names the object until the end of the delete phase (an un-condemn is stored at once) |
| `gc.commit_delete.before_unlink` | the commit object is not deleted yet |
| `gc.compact.after_segment_seal` | the output is sealed, nothing relocated: above the high-water mark, the open-time sweep removes it |
| `gc.compact.after_relocate` | relocations are in the index memtable only, the moves never reached a commit: the sweep removes the output, the old segment stays named and indexed |
| `gc.evidence.after_put` | the pass is complete |
| `gc.lost.after_marker` | the lost-list marker is durable, nothing reacted yet: the next open finds it standing and does the rest (the flags, the floor) |
| `gc.lost.before_clear` | the clearing pass is ready to remove the marker and has not: the next tenure repeats the pass |
| `gc.lost.after_clear` | the marker is gone: clean |

Every state between two points is recoverable: the list is a hint, deletes
are idempotent, a listed object that is gone is dropped from the list.

## Ledger

The collector `release`s each deleted file's bytes under its kind
(`Segments`, `Map`, `Index`, `Commits`) after the delete is durable. A
compaction output is charged from the headroom while it is written and trued
up when it is sealed. `gc/` evidence objects are not in the ledger (startup
accounting does not count them either).

## Steps and their bounds

A step runs units until its budget is spent, so it lasts at most the budget
plus one unit. Units: the mark's init (the root set and four listings); one
full `walk_nodes` of a root (one callback per stored node; interior nodes are
resident); 32 new leaves of a root (`× fanout` entries resolved, plus one
skip-set lookup per leaf of the root); the sort of about 262 144 live extents;
the condemn list (one write); one index flag; one recheck-and-delete decision;
one compaction copy or seal; the evidence write. The step-wide facts (retained
names, the index manifest, the rollback floor) are read once per step.

**The cost of the leaf walk grows with the square of the root (N25).** A
leaf unit resolves only its 32 new leaves, but it reaches them through
`walk_leaves_skipping`, which traverses the whole root and does one skip-set
lookup per leaf of the root. A mark therefore costs about `leaves² / 32`
lookups per root. At 16 KiB chunks and fanout 512 a 1 TiB volume has about
125 000 leaves: about 4 000 units of about 125 000 lookups each, fine per
unit at 1 TiB, over the step budget per unit near 8 TiB, and tens of seconds
of CPU per mark well before that. The fix is a range walk in the map
interface (walk leaves `from..from + n` of a root, or a resumable cursor), so
a unit costs its own leaves only; it is a plan item (N25), and M17.B measures
a 64 M-chunk mark against the budget.

## What the wiring must do

- Build the collector once, with the volume directory as its floor source,
  and keep it as long as the engine: the unnamed outputs and the moves not yet
  handed over live in memory only.
- Give every move a step or an urgent pass returns to the next cut
  (`MapTxn::rehint`) and name the output segments in that FULL.
- Call it only between cuts, with the map equal to the tip's root.

## Remote objects (phase 2)

A volume with a backend keeps copies of its segments, map packs, index runs
and commits in the bucket. The collector then deletes dead objects there too,
and compacts from segments that only the bucket holds. Everything above
(what is kept, condemn, grace, recheck, the condemned list) applies unchanged;
this section lists what is added. Without a backend none of it runs.

### What is deleted, and when

The collector deletes from the bucket the objects it would delete locally:
segments, map packs, index runs and commit objects that no root names. Two
more kinds of object become candidates:

- **Orphans of earlier epochs.** An object above the high-water mark is
  normally protected (it may belong to a cut in flight). It is released only
  when its epoch is below the current lease epoch **and** its id is below the
  first id this engine instance could allocate since it opened. An object of
  the current epoch above the mark is never condemned.
- **Objects only the bucket holds.** Packs, commits and segments that are not
  on the local disk are listed (see below) and judged by the same rules.
  **Index runs are the exception, and a known leak:** a run that only the
  bucket holds (a predecessor's, never installed in this host's index) is not
  listed, so no pass of this host condemns or deletes it, whatever its age.
  It costs bucket space only. `runs_without_local_file` in the remote gc status
  counts them after each scan.

An object waits `max(gc_grace, gc_remote_grace)` between condemn and delete
(default `gc_remote_grace` 240 s). The pressure grace of ADR-32 does not apply
to objects that may exist in the bucket. A delete needs a recheck mark that
began after the grace ended and after the volume's own EPOCH was confirmed.
Before that no request is sent, orphans included.

Commit objects follow extra rules:

- An EPOCH commit, a TRANSFER commit, the newest CONFIG at or below the
  authority tip, and any commit that does not decode are kept for good and
  never enter the condemned list (an unknown kind is kept). A commit counts
  as undecodable only when two complete reads of the bucket's copy return the
  same bytes and neither opens; a transport error, a read that differs from
  the next or a second read that fails is no verdict, and the commit waits.
- A commit is deletable only below the lowest of the authority window floor,
  the keep floor and the rollback floor, and only in ascending order: the
  next deletable commit is sent after the previous one is confirmed deleted.
  An unpublished CONFIG above the authority tip holds every remote commit
  delete.
- A commit DELETE needs a recorded, readable rollback floor. The reaper reads
  it again before and after the prep and refuses the key when it is missing,
  unreadable or not above the commit (`remote_unsent_floor`).
- The kind is read from the bucket's copy of the commit, once per tenure.
- The remote delete comes first; the local commit delete follows.

### The three stages of a delete

1. **Admit and queue (pass step, coordinator mutex held).** The verdict
   `Delete` for an object that may be in the bucket does not delete. The
   collector's remote half checks the extra conditions below and pushes the
   key, with a cancel flag, to a bounded queue; the object stays on the
   condemned list. The queue holds as many keys as the list (`MAX_ENTRIES`);
   results not yet drained count against the same bound. A full queue defers
   the key to the next step. Keys are admitted in the order of the condemned
   list (by kind, then by id), and only one commit is in flight at a time, in
   ascending order.
2. **Send (the reaper thread, no engine lock).** For each key the reaper
   checks the delete fence (lease `Live`, the token's epoch, and the time
   before `valid_until - delete_margin`), runs the prep, repeats the checks,
   reads the cancel flag, and sends **one** DELETE attempt with no retry.
   The prep of a segment drops its cache state and its inventory record
   (so an evicted segment leaves every listing before the request), and of a
   pack (`retire_pack`) its slab entries and its footer sidecar. If the prep fails or a check refuses, nothing is
   sent and the key is `unsent`. The reaper never takes the coordinator mutex.
3. **Local half (a later step, mutex held).** The step takes the results. For
   `Deleted` (and `AlreadyGone`) it runs the tail of the phase 1 delete: the
   local unlink, retire, the evidence line, the counters and the ledger. The
   delete mark of a segment is cleared only when no read token taken before
   it is alive. For any other result the object stays condemned and a later
   pass decides again from a new mark.

The order is remote first, then local: a crash leaves a superfluous copy,
never a missing one. The queue and the results are memory only; the condemned
list is the durable record and every other state is derived again from the
marks.

### What is never deleted

The collector deletes nothing in the bucket that any of these roots names:

- the FULL commits the local retained set keeps (`keep_floor` to the tip);
- every `Unpublished` pin, that is the publish backlog (commits not yet
  confirmed in the bucket) and what each names;
- the authority window: every FULL from the newest confirmed published FULL
  down to the lowest `chain_floor` the window records (two levels), and the
  commit objects of that range. The window is read as a pin source, after
  the `Unpublished` pins and then the authority tip, from one call, so a pin
  dropped between the reads is covered by the tip read after it;
- the newest CONFIG at or below the authority tip.

A mark fails closed when the window cannot be read or authenticated. With no
confirmed authority tip the roots read fails, the mark fails closed and
nothing is deleted from the bucket.

Two more conditions hold a segment. **A lease window**: a segment that any
root of the mark still has a hint into waits (the stale-hint rule), so a
successor that adopts a tip whose hints name it is never left with a missing
object. Such a deferral asks the engine for a cut until the window slides.
**The cross-epoch dedup gate**: a write may dedup into a segment of an earlier
epoch only after a mark of this tenure found the tip root hinting into it,
with the id confirmed in the segment's footer. Until then a hit in an
earlier-epoch segment is a miss and the write makes a new copy. The remote half
refuses to be built unless the index dedups at exactly the token's epoch;
the daemon raises that scope to the lease epoch at open, before any cut, and
again before every cut (it only rises).

Inventory records and listing sizes choose candidates and weigh the bucket;
they are never proof that an object exists or may go. A record is dropped
by the prep just before the DELETE (`retire_cache`), or by a `ConfirmGone`
404, which retires it the same way; a `ConfirmGone` 200 records it again.
A rebuild of the inventory replaces its records from one listing, which is
only a starting point.

### Faults

| fault | what happens |
|---|---|
| DELETE answers an error status | an error after the send is ambiguous, never unsent, and stops the batch; the object stays condemned and is judged again at a later pass |
| DELETE times out | ambiguous: never resent inside the call, never resent after the fence time; the batch stops at the first ambiguous key and the rest are unsent |
| DELETE applied, then the answer is an error | ambiguous, as above. The next pass sends again with every check repeated; the real client answers 200 for a missing key, which counts as `Deleted` |
| a request held in flight and landing late | the fence allows no new request after `valid_until - delete_margin`; a late landing removes only an object that no root of a later owner names (no later chain hints into a deleted object) |
| LIST fails | the scan keeps what it read. A `commits/` listing that is incomplete means no commit is deleted in that pass. A missing key is a cost, never a loss |
| fence refused or lease not `Live` | the whole batch is unsent |

Every ambiguous result keeps the object. A key is never reported as unsent
once a request may have left. After an ambiguous result for a key, no cancel
clears its delete mark.

A segment that left every listing before its DELETE was confirmed is checked
with one HEAD of its key. A pass queues the HEAD and the segment waits; the
answer is taken at a later step. A 404 whose `retire_cache` succeeds closes it
(the "already gone" path); a 404 whose `retire_cache` fails counts as a failed
confirmation and changes nothing. A 200 records it again and it is judged
from the start, and an error leaves it as it is. A pack, run or commit with
no listing is not asked about: it leaves the condemned list without a delete
record and the next scan decides (`unlisted_dropped`). An un-condemn of an object whose DELETE was sent is an integrity
event: logged at error level, counted, and the object stays listed.

**A lost segment that may still be used is not forgotten.** An unlisted
condemned segment may still be used when the mark has a live extent in it,
when an entry that resolves to nothing may live in it (its hint, or an index
candidate no footer confirmed), or when a retained or pinned FULL names it.
Then a queued DELETE of it is cancelled, a local half still waiting is stopped,
and after a confirmed 404 the entry, the flag and the list entry stay, so
dedup offers none of its chunks: one error line per segment, counted in
`repair_lost`. It also counts as a pending repair (`repairs_pending`) from the
moment it is found, so a detach answers `not_durable`. Without a remote half the rule is the same, with the error line
only. Once nothing uses it the next pass forgets it; the count is not lowered.

### Cancel and drain

Each queued key carries a cancel flag. An abort of the pass, an un-condemn or
a new verdict sets it first, and the reaper reads it after the prep and
right before the send. Dropping the reaper stops and joins its worker. Queued
keys settle `Unsent(Closed)`; the running batch stops before its next key; a
request already sent completes and settles `Deleted`, `AlreadyGone` or
`Ambiguous`, and the join waits for it; a dead worker settles a key that may
have been sent as `Ambiguous`. Nothing is lost because the condemned list is
the record.

### Listing the bucket

The collector's listings add the bucket-only ids: segments through the tier's
inventory (its one paged LIST), packs and commits through a wrapper over the
scanned `map/` and `commits/` pages; index runs are not listed from the bucket (the
leak above). The scan lists `map/`, `index/`, `commits/` and `gc/` by pages. A key
the strict parser does not know for its directory is counted and never
becomes a candidate. A scan is due when its stamp
(`state/gc/remote-scan`, a hint) is older than `gc_remote_scan`; the driver
thread scans at arm, when due and on request (see "The daemon wiring"). A deleted pack or commit is not listed again for the rest of the
tenure. Incomplete multipart uploads are not objects: a LIST does not return
them and nothing here removes them.

### Compaction from bucket-only sources

A compaction source that is not on the local disk (for example an evicted
segment) is read in the bucket. Its live extents are sorted by offset and
merged into ranges: neighbours join while each gap is under 1 MiB, the
group's gaps together stay under 1 MiB and the span is at most 8 MiB, so a
group fetches at most its live bytes plus 1 MiB. The ranges are fetched with
class `Gc` (never hedged, never persisted) into a scratch of at most one
source segment; sources are fetched one at a time. The fetch runs on a
dedicated source-read thread of the half, never under the coordinator mutex. GET bytes are paced by a
token bucket (`gc_remote_get_rate`, default `gc_rate`) that counts bytes
fetched, not written. Extents read this way are verified by id as a scan
verifies them; a corrupt or unauthenticated source is skipped and reported.
The output is a new local segment whose extents are re-sealed with fresh
salts, published like any other. With a backend the synchronous urgent pass
does not compact while no delete can land (the authority is not confirmed, so
the lease is not `Live`, or there is no confirmed authority window), because
compaction uses space and frees none. That pass also compacts only sources it
can read at once, never one that only the bucket holds; the regular pass
fetches those, a step at a time. The ladder's own compact step is the stepped
urgent pass, which moves no compaction bytes (see "The space ladder"): it
deletes what is eligible.

### Settings and counters

Library settings (`RemoteConfig`; the daemon keys are `gc_remote_grace_ms`,
`gc_remote_scan_ms` and `gc_remote_get_rate`, see [cli.md](cli.md#lunixdtoml)):

| setting | default | meaning |
|---|---|---|
| `gc_remote_grace` | 240 s | grace of an object that may be in the bucket; the delete waits `max(gc_grace, gc_remote_grace)`; at least the client's call span for a PUT of 32 MiB plus the lease's clock-skew allowance (72 s with the defaults, the documented minimum); refused at load and at attach below that. An index run or a map pack waits longer when its own upload span is longer (see "One grace") |
| `gc_remote_scan` | 7 days | longest age of the last full bucket scan before an attach scans again; above zero |
| `gc_remote_get_rate` | `gc_rate` | bytes per second compaction may GET from the bucket |

Counters, one per cause. The half's (`remote_stats`): `deleted` (`Deleted`
and `AlreadyGone` together), `ambiguous`, `unsent_fence`, `unsent_prep`,
`unsent_cancel`, `unsent_floor`, `unsent_busy` (a busy or closed key),
`gone_confirmed`, `gone_rerecorded`, `gone_failed`, `uncondemn_after_send`,
`commit_kept_undecodable`, `queue_full`, `reaper_closed`, `unlisted_dropped`,
`deferred_stale_hint`, `r8_cuts`, `kinds_closed`, `heads_closed`,
`source_bytes_fetched`, `sources_skipped`, `source_answer_faults`,
`local_half_failed`. The reaper's own (`ReapStats`): `remote_deleted`,
`remote_gone` (a 404 from the backend; the real client's bulk DELETE never
yields it, since a missing key answers 200), `remote_ambiguous`,
`remote_unsent_fence`, `remote_unsent_prep`, `remote_unsent_cancel`,
`remote_unsent_floor` and `unsent_other` (a refused key, a stopped batch, a
close). Bytes
in the ledger are local bytes: an object that is not on the local disk weighs
0 there, and its bucket size is reported apart.

### Crash points

| point | after it |
|---|---|
| `gc.remote.after_condemn` | the list is durable, flags may be missing: set again with a fresh grace at load (`reconcile`) |
| `gc.remote.before_delete_batch` | the verdict was made, the queue is memory only: the next pass decides again |
| `gc.remote.after_forget` | an evicted segment's record is forgotten and no DELETE was sent: the next pass finds it unlisted, the HEAD answers 200, and it is judged again |
| `reap.before_send` | the key was checked and prepared, no request: as `gc.remote.after_forget` |
| `reap.after_send` | the request is on the wire, no result seen: as the next row |
| `gc.remote.after_delete_batch` | the DELETE returned, no local step: the next pass sends again (200 for a missing key is `Deleted`) and the local half follows; an evicted segment is closed by a 404 from the HEAD |
| `gc.remote.commit_delete.after` | the remote commit is gone, the local one may remain: ascending order keeps higher commits present, the local delete is retried |
| `gc.remote.after_evidence_put` | the local evidence object is durable; the publisher uploads it later, and a lost one costs only evidence |
| `gc.remote.repair.before_unlist` | a repair is confirmed, the entry is still on the stored list: the next pass repeats the decision (HEAD, unlist) |
| `gc.remote.repair.after_unlist` | the entry and its flag are gone and the object is on the bucket: nothing is listed again |
| `sync.repair.before_put` | the publisher verified the local copy, nothing was sent: the collector's next ask repairs again |
| `sync.repair.after_put` | the object is on the bucket, the confirming HEAD was not made: the next ask finds 200 at the local size |
| `sync.repair.after_head` | the repair is confirmed in memory only: the next ask confirms it again |
| `compact.fetch.after_get` | the scratch is memory only and nothing is written; the next pass fetches the source again |

The invariant at every point: no object a root names is missing from both
the local store and the bucket.

### The daemon wiring (`lunixd`)

A volume with a backend runs the remote half in `lunixd`. The collector of the
engine is built at open with an unarmed switch (`SwitchHalf`): unarmed it never
vouches, never admits and never deletes. Every admit answers `Later`, every
commit-kind and listing question answers "not known", and the grace regime is
already `max(gc_grace, gc_remote_grace)`.

After the attach returned, the **remote driver** thread `lunixd-remote-<volume>`
brings one tenure up in this order, each step needing the result of the one
before it, and holds no daemon lock across a bucket call:

1. `passfloor::seed`: seeds the pass number above every `gc/<pass>` evidence
   object of an earlier owner (a LIST failure leaves the half unarmed).
2. The warm-up: the index warmer runs to the end, so the index is `complete`
   (a volume whose index is whole needs none). While the index is lazy, `gc`
   is refused.
3. The tier's inventory of the bucket, built once per tenure (the only
   `rebuild_inventory_now` of the process; never on a runtime thread).
4. The first scan of the bucket (`Scanner::run`, at arm), which stamps
   `state/gc/remote-scan`. A scan whose stamp is older than `gc_remote_scan_ms`
   (default 7 days) at the arm is run again.
5. The commit reads: `PublishRoots`, the commit memo, and the warm-up of every
   non-local window FULL and every listed commit the local store lacks.
6. The reaper, the lease view and the half, over the confirmed claim.
7. Arm: the switch stores the half. The collector **adopts** it at its next
   step and samples the half's confirm instant there, on its own thread.
   A mark that began at or before that instant reads `Before`, so a mark that
   spans the arm never vouches for a delete. Status `remote_gc.armed` is true
   from adoption, not from storage.

Until adoption the collector logs `gc: the commits/ listing is incomplete; no
commit is deleted in this pass` at every pass. That is expected: the unarmed half
cannot say that commits were listed. It means no commit is deleted yet, not that
anything is wrong. After adoption the warning stops.

After that the driver polls the closed state of the half's workers (reaper,
kinds, heads, commit reads) once a second. On any closed flag it logs an
error, writes the audit event `remote_half_closed`, shows
`remote_gc.closed`, and **rebuilds** the half: the driver closes the old half's
admits, waits for its reaper to be idle, builds and fully warms a new half, and
offers it; the collector's next step swaps the pointer, and the driver drops the old half off every
mutex. If the rebuild fails twice the half stays closed until the next attach,
`remote_gc.compaction_off_until_reattach` is set, the audit event
`remote_compaction_off` is written, and **compaction stays off until the
volume is attached again** (space, not safety: nothing is deleted from a half
that is closed, and no compaction runs while no delete can land). A commit-kind
read that fails the whole tenure backs the extra pass off (a doubling pause up
to five minutes, counted as `kind_read_backoffs`).

A repair of a referenced object whose DELETE may have landed is audited:
`gc_repair_put` (the publisher put the object back from its local copy) and
`gc_repair_lost` (no copy left, or another size under the same id; publication
halts). Both carry the bucket-relative key only (`segments/<id>`), never a URL
or a credential. Status `remote_gc.repair{queued, done, lost}` counts the
repairs, `remote_gc.unproven` the segments the evictor kept because the bucket
did not hold them at the local size, and a detach with a repair queued answers
`not_durable`.

The driver also scans again when the stamp says a scan is due (every
`gc_remote_scan_ms`), after a failed periodic scan with a growing pause, and on
`gc --remote-scan` (the only way a request reaches the scanner: the call waits
on a desk the driver serves). After each scan it prunes `gc/` evidence beyond
the newest 1024 objects (only keys of the form `gc/<16 hex digits>`; skipped on
a closed reaper).

**One grace.** `gc_remote_grace_ms` (default 240 s) is the one grace of both the
tier's delete marks and the half. It has a floor: the client's call span for
a PUT of 32 MiB (its call cap plus the body at the minimum rate) plus
the lease's clock-skew allowance, 72 s with the defaults (the default floor and
the documented minimum), so that an object a PUT of this host may still be putting
has landed or failed before the grace ends. It is checked at config load against
the defaults and again at every attach against the client that attach built and
the volume's skew allowance, and refused below it. A volume that gained its
backend by a live `backend add` does not go through that check until its next
attach. The floor bounds the client's wait for a PUT, not a commit on the
server after the client gave up (for example the completion of a multipart
upload): it assumes the server does not land an object later than the call span.

Segments, commits and evidence are never uploaded above 32 MiB. Index runs and
map packs have no size bound of their own (a size-tiered merge grows a run, and
a commit writes one pack with all its dirty leaves): they go up in parts, up to
`part_size` times S3's 10 000 parts (above that the upload is refused), in one
upload whose deadline is the call span of its length. A condemned run or pack
therefore waits, per object, the longer of the grace above and the call span of
its own size (the size in the condemned entry) plus the clock-skew allowance,
with the figures of the client the attach built. This holds in the whole pass,
the urgent pass and every recheck. An object with no size or size 0, or an unarmed
half, is not deleted. Segments and commits keep the one grace.

A long upload can outlast the lease. A late landing after a fence or a takeover
is safe for runs and packs: ids carry the epoch and are never reused, an
object's content is immutable (the same host publishes an unpublished one again
from the same sealed file, so the same bytes land), and another owner's chain
never names it, so there it is at worst an orphan.

Such an upload is stopped, and the multipart upload aborted, within a fraction
of a second once the publisher stops, would no longer get a permit (the lease is
fencing or fenced) or starts a new generation. The client restarts a failed one
only within its call cap; after that the publisher looks with a HEAD before it
sends again, also after a completion that did not answer in time. No part and
no completion starts after the upload's deadline. A completion may take as long
as one request of the object's whole length (`request_timeout` plus the length
at the minimum rate), cut by the deadline. A completion refused with a conflict
(409) did not land: the client aborts and, within the call cap, makes a new
upload without a look. After any other failed completion the client aborts and
looks at the key first, since it may have landed (a lost answer sent again is
answered `NoSuchUpload`). The publisher's own uploads run one file-backed upload
at a time, beside the small ones and not counted against their byte budget; one
waiting in the queue does not hold back the repairs and HEADs the collector asks
for. A repair is outside that limit: its PUT of a large map pack can run beside
the publisher's, and is not counted against the byte budget either.

**Stop.** Before a lease release (and at a quiesce) the stop runs in order: the
driver, the readahead, the warmer, the half's admits close, the reaper is waited
idle and its settled results are drained into the collector (the daemon's
`gc_drain_remote`, bounded), then the half's workers are joined and the evictor
stops. After that nothing in the process can send a bucket DELETE or evict, and
the lease release is refused unless the reaper is idle and the evictor joined.
A result lost at a stop is settled by the next tenure.

**Live add.** A volume that gains a backend by `backend add` while attached keeps a
collector with no half until its next attach. Local GC never sends a DELETE without
a half, so this costs space in the bucket and nothing else; status says `remote gc
starts at next attach`.

**Records of the half.** Three rules of its memory:

- A commit the bucket answered 404 for is remembered as absent for the
  tenure (`RemoteCommitStore` never does). This is sound because the collector
  asks only for commits that were published before they were named. A store that
  answered a false 404 for a pinned FULL would stop every mark until the half is
  rebuilt.
- An object whose bucket copy is deleted and whose local half was still
  unfinished, found referenced, is stopped there: the log line says its local
  half is stopped and that what is left locally is the last copy. It is counted
  in `uncondemned_after_send` and kept out of the evictor.
- A confirmed remote delete whose local half fails (or is refused by the store)
  stays pending and is retried at every step; it is logged once and counted
  (`local_half_failed`) and does not make the step write the index and the
  condemned list again.

The daemon keys are `gc_remote_grace_ms`, `gc_remote_scan_ms` and
`gc_remote_get_rate` ([cli.md](cli.md#lunixdtoml)); the request is `gc` with
`remote_scan` ([control-protocol.md](control-protocol.md)); `lunix gc --status`
and `volume_status` show the counters. `fsck --bucket` ([fsck.md](fsck.md))
checks the bucket read only.
