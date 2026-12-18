//! `GcControl`: how the daemon reaches the collector (plan M12 step 12,
//! DESIGN §11, `docs/reference/gc.md` "Where it runs").
//!
//! The coordinator mutex makes every caller the collector's single caller:
//! each entry here runs the collector on the calling thread (a control-call
//! thread, the space gate's thread) under that mutex, so a requested pass, a
//! dry run or the ladder's urgent pass never runs during a cut, and always
//! with the in-memory map at the tip (the hook's precondition). The ladder
//! waits for the coordinator, never the reverse: the coordinator never parks
//! in the space gate (`reserve_headroom` does not wait), and a write parks in
//! the gate before it takes a `write_seq`, so a cut never waits for a parked
//! write.
//!
//! A requested pass releases the mutex between steps and pauses there (a
//! condvar wait: a few ms after a step that worked, longer in the grace), so
//! cuts, the background steps, a quiesce and the ladder get the mutex between
//! two steps. Every entry checks `closing` under the mutex: once a quiesce
//! began, no collector call starts, and a waiting requested pass wakes and
//! ends `Closed`. Moves of any pass go to the next cut, as for a background
//! step.

use std::sync::atomic::Ordering;
use std::time::Duration;

use lunix_iface::gc::{
    Collector, GcBudget, GcPassSummary, GcProgress, GcState, GcStats, GcView, TipInfo,
};
use lunix_iface::index::IndexMode;
use lunix_iface::{Error, ErrorKind, Result};

use crate::coord::Coord;
use crate::engine::{lock, stopped, Inner};
use crate::pressure::Pressure;
use crate::recover::high_water;

/// The pause of a requested pass between two steps that did work: the other
/// users of the coordinator mutex get it in between.
const STEP_PAUSE: Duration = Duration::from_millis(5);

/// The slice of an expedited urgent pass when no budget is configured.
const STEP_SLICE: Duration = Duration::from_millis(200);

/// The pause while the pass waits out its grace, or after a step that could
/// do nothing yet (compaction at its rate cap).
const IDLE_PAUSE: Duration = Duration::from_millis(100);

/// The minimum pause between two urgent passes run because commits fail for
/// space (each is a full mark); it doubles while they free nothing.
pub(crate) const SPACE_URGENT_MIN: Duration = Duration::from_secs(2);

/// The longest such pause.
const SPACE_URGENT_MAX: Duration = Duration::from_secs(60);

/// How often a requested pass is asked for again when the collector went
/// idle without finishing it (another caller's step abandoned it after an
/// error, or the pass in progress ended first) before the request fails.
const MAX_ASKS: u32 = 4;

/// How many steps of a requested pass may find the map ahead of the tip (a
/// cut failed after its re-hints) before the request fails `Busy`.
const MAX_BUSY: u32 = 50;

fn no_collector() -> Error {
    Error::Unsupported {
        what: "gc on a volume without a collector",
    }
}

impl Inner {
    /// Not failed and not quiesced. Called under the coordinator mutex.
    fn check_open(&self) -> Result<()> {
        if self.is_failed() {
            return Err(stopped());
        }
        if self.closing.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        Ok(())
    }

    /// The index of an imported volume is not whole until its runs and the
    /// footers of its segments are loaded: a miss proves nothing, and a pass
    /// would delete on the strength of one. Every way into the collector (a
    /// requested pass, a dry run, a step, an urgent pass, an expedite) passes
    /// this one gate.
    fn index_whole(&self) -> Result<()> {
        match self.index.mode() {
            IndexMode::Complete => Ok(()),
            IndexMode::Lazy => Err(Error::IndexLazy),
        }
    }

    /// True when the hook's precondition holds: between cuts, the in-memory
    /// map equal to the tip's root, no dirty leaf.
    pub(crate) fn map_at_tip(&self, co: &Coord) -> bool {
        self.map.root() == co.tip.map_root && self.map.dirty_leaf_count() == 0
    }

    /// Calls `f` with the collector and a view of the durable tip, then
    /// publishes the collector's status. The caller holds the coordinator
    /// mutex (`co`).
    ///
    /// # Errors
    /// `Unsupported` without a collector, `Busy` when the map is not at the
    /// tip, else what `f` returns.
    pub(crate) fn with_collector<R>(
        &self,
        co: &mut Coord,
        f: impl FnOnce(&mut dyn Collector, &GcView<'_>) -> Result<R>,
    ) -> Result<R> {
        let Some(params) = self.gc_params_now() else {
            return Err(no_collector());
        };
        // S-1: nothing local is deleted while the attach is `Claiming`.
        if !self.local_gc_ok() {
            return Err(Error::Busy {
                what: "the attach is not confirmed",
            });
        }
        self.index_whole()?;
        if !self.map_at_tip(co) {
            return Err(Error::Busy {
                what: "the map is ahead of the tip",
            });
        }
        let Coord {
            tip,
            retained,
            newest_config,
            collector,
            moved: self_moved,
            ..
        } = co;
        let Some(collector) = collector.as_mut() else {
            return Err(no_collector());
        };
        let view = GcView {
            retained: retained.as_slice(),
            tip: TipInfo {
                commit_seq: tip.common.commit_seq,
                map_root: tip.map_root,
                chain_floor: tip.chain_floor,
                high_water_mark: high_water(retained),
                newest_config: *newest_config,
            },
            pins: &*self.pins,
            map: &*self.map,
            index: &*self.index,
            segments: &*self.segments,
            packs: &*self.packs,
            commits: &*self.commits,
            commit_codec: &*self.commit_codec,
            extents: &*self.extents,
            state: &*self.gc_state,
            space: &*self.space,
            clock: &*self.clock,
            params,
        };
        // The level of the last tick (it already carries the 5 s hold, so the
        // flag does not flap): the collector may run recheck-only passes.
        let pressure = self.pressure_now();
        collector.set_pressure(pressure != Pressure::Normal);
        collector.set_segment_grace(pressure.segment_grace(self.cfg.gc_pressure_grace));
        let r = f(&mut **collector, &view);
        if r.is_err() {
            // Moves a failed call sealed before it failed reach the next cut
            // (M17.B stack review M-2).
            self_moved.extend(collector.take_moved());
        }
        let mut st = collector.status();
        st.requests = self.gc_requests.load(Ordering::Acquire);
        if let Some(refs) = &self.refs {
            // One report per call: the mark that finished (its snapshot, taken
            // now when the mark began in this very call, then the comparison
            // and the judgement of what it condemned), then the mark that
            // began and still runs (its snapshot). The tip cannot change
            // inside one call.
            let report = collector.take_mark_report();
            let now = self.clock.monotonic();
            let mut t = lock(refs);
            if let Some(report) = report {
                for f in &report.finished {
                    if f.began_in_call {
                        t.mark_started(f.refs.tip);
                    }
                    t.rebase(&f.refs);
                    if let Some(c) = &f.condemned {
                        t.judge(c, now);
                    }
                }
                if let Some(seq) = report.started {
                    t.mark_started(seq);
                }
            }
            t.note_collector(&st.reclaim, now);
            st.refs = Some(Box::new(t.stats()));
        }
        *lock(&self.gc_status) = st;
        r
    }

    /// Waits `d` between two steps of a requested pass, or less when a
    /// quiesce begins.
    fn pause(&self, d: Duration) {
        let g = lock(&self.gc_wake.0);
        if self.closing.load(Ordering::Acquire) {
            return;
        }
        let _ = self
            .gc_wake
            .1
            .wait_timeout(g, d)
            .unwrap_or_else(|p| p.into_inner());
    }

    /// `GcControl::run_pass`. A dry run is one call on the coordinator.
    ///
    /// A pass asks for one now (whether or not one is due) and steps it to
    /// its end, pausing between steps without the coordinator mutex. The
    /// call returns once a pass that started after it ended: the next pass
    /// to end when the collector was idle (the requested one, or an urgent
    /// pass, whose mark began after the call), else the one after the pass in
    /// progress (its view predates the call; the ladder's fresh pass, which
    /// clears the request, counts as that pass; finishing the pass in
    /// progress does not). The answer covers every pass that ended while
    /// the call waited: counts summed, `bytes_freed` and
    /// `segments_compacted` from the collector's counters, `pass` the newest
    /// evidence number. So a call that found a pass in its grace reports what
    /// that pass freed too.
    pub(crate) fn run_pass(&self, dry_run: bool) -> Result<GcPassSummary> {
        let Some(budget) = self.cfg.gc_budget else {
            return Err(no_collector());
        };
        let mut co = self.lock_coord();
        self.check_open()?;
        if dry_run {
            return self.with_collector(&mut co, |c, v| c.dry_run(v));
        }
        // Before the request: a refused pass must not leave one pending.
        self.index_whole()?;
        let c = co.collector.as_mut().ok_or_else(no_collector)?;
        let start = c.stats();
        let need = start.passes
            + match c.status().state {
                None => 1,
                Some(_) => 2,
            };
        ask(&mut **c)?;
        drop(co);
        let _waiting = Waiting::new(self);
        let mut acc = Answer::new(start);
        let mut asks = 1u32;
        let mut busy = 0u32;
        loop {
            let pause = {
                let mut co = self.lock_coord();
                self.check_open()?;
                let c = co.collector.as_mut().ok_or_else(no_collector)?;
                acc.observe(&**c);
                if acc.passes() >= need {
                    return Ok(acc.summary(&**c));
                }
                if c.status().state.is_none() {
                    if asks == MAX_ASKS {
                        return Err(Error::Refused {
                            why: "the requested gc pass was abandoned (see the log)",
                        });
                    }
                    asks += 1;
                    ask(&mut **c)?;
                }
                let read = c.stats().compaction_read;
                match self.with_collector(&mut co, |c, v| c.step(v, budget)) {
                    Ok(p) => {
                        let read_more = co
                            .collector
                            .as_ref()
                            .is_some_and(|c| c.stats().compaction_read > read);
                        let pause = step_pause(&p, read_more);
                        co.absorb(p);
                        let c = co.collector.as_ref().ok_or_else(no_collector)?;
                        acc.observe(&**c);
                        if acc.passes() >= need {
                            return Ok(acc.summary(&**c));
                        }
                        pause
                    }
                    // A cut failed after it applied re-hints: wait for the
                    // next one (bounded).
                    Err(e) if e.kind() == ErrorKind::Busy && busy < MAX_BUSY => {
                        busy += 1;
                        IDLE_PAUSE
                    }
                    Err(e) => return Err(e),
                }
            };
            self.pause(pause);
        }
    }

    /// A commit failed for space (the host file system is full: a destage
    /// `AfterSpace`, an index run that cannot be written): the volume cannot
    /// commit, and the gate's ladder may never be asked (its reservations
    /// still fit). Runs GC's urgent pass here, on the coordinator, wanting the
    /// dirty bytes: it deletes what a pass condemned once the floor grace ran,
    /// condemns what is dead and compacts if still short. Not again within
    /// `space_backoff` of the end of the last urgent pass (this one or the
    /// ladder's); the backoff doubles while they free nothing.
    pub(crate) fn space_short(&self, co: &mut Coord) {
        if self.cfg.gc_budget.is_none()
            || co.collector.is_none()
            || self.check_open().is_err()
            || !self.map_at_tip(co)
        {
            return;
        }
        let now = self.clock.monotonic();
        if co
            .last_space_urgent
            .is_some_and(|t| now < t.saturating_add(co.space_backoff))
        {
            return;
        }
        let want = self
            .overlay
            .dirty_bytes()
            .max(u64::from(self.cfg.chunk_size));
        let res = self.with_collector(co, |c, v| c.urgent(v, want));
        co.last_space_urgent = Some(self.clock.monotonic());
        match res {
            Ok(p) => {
                tracing::info!(
                    want,
                    freed = p.freed,
                    "a commit failed for space: gc urgent pass"
                );
                co.space_backoff = self.next_backoff(co, co.space_backoff, p.freed);
                co.absorb(p);
            }
            // A lazy index (an imported volume still loading) is not a
            // failure of the pass and not a reason to back off: nothing ran,
            // and the next failing commit asks again.
            Err(Error::IndexLazy) => {
                tracing::info!("a commit failed for space; gc waits until the index is whole");
            }
            Err(e) => {
                co.space_backoff = co.space_backoff.saturating_mul(2).min(SPACE_URGENT_MAX);
                tracing::warn!(error = %e, "a commit failed for space; the gc urgent pass failed");
            }
        }
    }

    /// The pause after an urgent pass that freed `freed` bytes, from the
    /// pause `cur` before it: back to the minimum after one that freed bytes,
    /// at most the floor grace after one that condemned (what it condemned
    /// can go then, not later), else doubling to the maximum.
    fn next_backoff(&self, co: &Coord, cur: Duration, freed: u64) -> Duration {
        let st = co.collector.as_ref().map(|c| c.status());
        let condemned = st.as_ref().is_some_and(|s| s.condemned_pending > 0);
        // Only a segment that time can free: one held for a FULL waits for a
        // commit, so it does not shorten the pause.
        let segments = st.as_ref().is_some_and(time_frees_a_segment);
        let doubled = cur.saturating_mul(2).min(SPACE_URGENT_MAX);
        if freed > 0 {
            SPACE_URGENT_MIN
        } else if condemned {
            let in_force = self.pressure_now() != Pressure::Normal;
            let cap = condemn_wait(
                self.floor_grace(),
                self.cfg.gc_pressure_grace,
                in_force && segments,
            );
            doubled.min(cap).max(SPACE_URGENT_MIN)
        } else {
            doubled
        }
    }

    /// `GcControl::run_urgent`: the ladder's urgent pass; its moves go to the
    /// next cut. Returns the bytes freed. Counts as the last urgent pass for
    /// `space_short`.
    ///
    /// **Stepped (ADR-33 W8, B2 measurement of 2026-11-29):** the collector
    /// is called in budgeted slices (`Collector::expedite`), each under the
    /// coordinator mutex, the mutex released between slices (the cuts, the
    /// forced FULLs of a full volume, discards, FLUSH and a detach get in; a
    /// synchronous mark held it for 50 s). The call returns when the pass
    /// has deleted what it could (it never compacts here) or ended. A collector that cannot step
    /// answers with its synchronous urgent pass in the first slice.
    ///
    /// The ladder asks for it again while writes stay parked; it has a
    /// back-off of its own (ADR-32, P5): not within the pause after the last
    /// urgent pass of either path (2 s, doubling to 60 s while ladder passes
    /// free nothing; unlike `space_short`'s, a successful commit does not
    /// reset it), in which case it frees nothing and returns at once. A call
    /// that found the pass in its compaction does nothing and does not count.
    pub(crate) fn run_urgent(&self, want_bytes: u64) -> Result<u64> {
        let mut co = self.lock_coord();
        self.check_open()?;
        let now = self.clock.monotonic();
        let pause = self.full.ladder_backoff_at(now);
        if co
            .last_space_urgent
            .is_some_and(|t| now < t.saturating_add(pause))
        {
            return Ok(0);
        }
        let started = now;
        let freed_before = co.collector.as_ref().map_or(0, |c| c.stats().bytes_freed);
        let passes_before = co.collector.as_ref().map_or(0, |c| c.stats().passes);
        let mut calls = 0u32;
        let mut busy = 0u32;
        let mut freed = 0u64;
        let mut left = false;
        let mut failed: Option<Error> = None;
        loop {
            // Slices after the first only while the pass is in its mark or
            // delete phases (the background steps run the same pass between
            // our slices): everything eligible goes once the mark is paid for.
            if calls > 0 {
                let Some(c) = co.collector.as_ref() else {
                    break;
                };
                // Idle with no pass ended since we began is the pass in its
                // finishing step (the state has no name for it), not its end.
                let st = c.status().state;
                if st == Some(GcState::Compacting)
                    || (st.is_none() && c.stats().passes > passes_before)
                {
                    freed = freed.max(c.stats().bytes_freed.saturating_sub(freed_before));
                    break;
                }
            }
            let budget = self.gc_budget_now().unwrap_or(GcBudget {
                max_duration: STEP_SLICE,
                max_bytes: 0,
            });
            let state_before = co.collector.as_ref().and_then(|c| c.status().state);
            match self.with_collector(&mut co, |c, v| c.expedite(v, want_bytes, budget)) {
                Ok(p) => {
                    calls += 1;
                    freed = freed.saturating_add(p.freed);
                    let done = p.done;
                    co.absorb(p);
                    if calls == 1 && done && freed == 0 && state_before == Some(GcState::Compacting)
                    {
                        left = true;
                    }
                    if done {
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Busy && busy < MAX_BUSY => {
                    busy += 1;
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
            drop(co);
            self.pause(STEP_PAUSE);
            co = self.lock_coord();
            self.check_open()?;
        }
        // Only a pass that ran counts for the pause.
        // A lazy index ran nothing either: no pause, no back-off growth.
        let counts = !left
            && !matches!(&failed, Some(e) if matches!(e.kind(), ErrorKind::Busy | ErrorKind::Unsupported | ErrorKind::IndexLazy));
        if counts {
            co.last_space_urgent = Some(self.clock.monotonic());
            let next = if failed.is_some() {
                pause.saturating_mul(2).min(SPACE_URGENT_MAX)
            } else {
                self.next_backoff(&co, pause, freed)
            };
            self.full.set_ladder_backoff(next);
            // The ladder's own run (B2 measurement): what it asked, freed and
            // took, the pause it ran after and sets, what is still listed.
            let st = co.collector.as_ref().map(|c| c.status());
            tracing::info!(
                want = want_bytes,
                freed,
                failed = failed.is_some(),
                calls,
                took_ms = u64::try_from(self.clock.monotonic().saturating_sub(started).as_millis())
                    .unwrap_or(u64::MAX),
                pause_ms = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX),
                next_ms = u64::try_from(next.as_millis()).unwrap_or(u64::MAX),
                condemned_pending = st.as_ref().map_or(0, |s| s.condemned_pending),
                condemned_segments = st.as_ref().map_or(0, |s| s.condemned_segments),
                condemned_segments_held = st.as_ref().map_or(0, |s| s.condemned_segments_held),
                commit = co.tip.common.commit_seq.0,
                "gc: the space ladder ran an urgent pass"
            );
        }
        match failed {
            Some(e) => Err(e),
            None => Ok(freed),
        }
    }

    /// The urgent pass's grace: 10 s plus twice `read_timeout` (the
    /// collector's `grace_floor`; the engine names no collector crate).
    fn floor_grace(&self) -> Duration {
        self.cfg.gc_params.map_or(SPACE_URGENT_MAX, |p| {
            Duration::from_secs(10).saturating_add(p.read_timeout.saturating_mul(2))
        })
    }
}

/// True when a listed segment waits only for its grace: more are listed than
/// are held for a FULL.
fn time_frees_a_segment(s: &lunix_iface::gc::GcStatusSnapshot) -> bool {
    s.condemned_segments > s.condemned_segments_held
}

/// How long what a pass condemned waits before it can go: the floor grace,
/// or, when the short segment grace is in force (`short_in_force`: the
/// pressure is raised or urgent and a listed segment can use it), the short
/// grace plus 1 s (the recheck mark after it). Map packs, index runs and
/// commit objects wait the floor whatever the key says.
fn condemn_wait(floor: Duration, short: Option<Duration>, short_in_force: bool) -> Duration {
    match short {
        Some(g) if short_in_force => g.saturating_add(Duration::from_secs(1)).min(floor),
        _ => floor,
    }
}

/// Asks `c` for a pass now.
fn ask(c: &mut dyn Collector) -> Result<()> {
    if c.request_pass() {
        Ok(())
    } else {
        Err(Error::Unsupported {
            what: "a gc pass on request (this collector keeps its own schedule)",
        })
    }
}

/// The pause after a step: longer when the pass waits out its grace or the
/// step could do nothing (compaction at its rate cap: it read nothing).
fn step_pause(p: &GcProgress, compaction_read: bool) -> Duration {
    let idle = match p.state {
        GcState::Grace => true,
        GcState::Compacting => !compaction_read && p.moved.is_empty() && p.freed == 0,
        _ => false,
    };
    if idle {
        IDLE_PAUSE
    } else {
        STEP_PAUSE
    }
}

/// Counts a waiting `run_pass` in the published status
/// (`GcStatusSnapshot::requests`) while it lives.
struct Waiting<'a>(&'a Inner);

impl<'a> Waiting<'a> {
    fn new(inner: &'a Inner) -> Self {
        let n = inner.gc_requests.fetch_add(1, Ordering::AcqRel) + 1;
        lock(&inner.gc_status).requests = n;
        Self(inner)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let n = self.0.gc_requests.fetch_sub(1, Ordering::AcqRel) - 1;
        lock(&self.0.gc_status).requests = n;
    }
}

/// What `run_pass` answers: the passes that ended while it waited.
struct Answer {
    start: GcStats,
    seen: u64,
    sum: GcPassSummary,
}

impl Answer {
    fn new(start: GcStats) -> Self {
        Self {
            start,
            seen: start.passes,
            sum: GcPassSummary::default(),
        }
    }

    fn passes(&self) -> u64 {
        self.seen
    }

    /// Adds the last pass's summary when a pass ended since the last look
    /// (a pass ends at most once between two looks in practice; the counters
    /// below are exact in any case).
    fn observe(&mut self, c: &dyn Collector) {
        let now = c.stats().passes;
        if now > self.seen {
            if let Some(p) = c.status().last_pass {
                let s = &mut self.sum;
                s.pass = s.pass.max(p.pass);
                s.segments_condemned += p.segments_condemned;
                s.segments_deleted += p.segments_deleted;
                s.packs_deleted += p.packs_deleted;
                s.runs_deleted += p.runs_deleted;
                s.commits_deleted += p.commits_deleted;
                s.bytes_moved += p.bytes_moved;
            }
            self.seen = now;
        }
    }

    fn summary(&self, c: &dyn Collector) -> GcPassSummary {
        let now = c.stats();
        GcPassSummary {
            bytes_freed: now.bytes_freed.saturating_sub(self.start.bytes_freed),
            segments_compacted: now
                .segments_compacted
                .saturating_sub(self.start.segments_compacted),
            ..self.sum.clone()
        }
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    const FLOOR: Duration = Duration::from_secs(30);
    const SHORT: Option<Duration> = Some(Duration::from_millis(2_000));

    #[test]
    fn the_short_grace_bounds_the_back_off_only_when_it_is_in_force_for_a_listed_segment() {
        // In force and a segment listed: 2 s grace plus the recheck's 1 s.
        assert_eq!(condemn_wait(FLOOR, SHORT, true), Duration::from_secs(3));
        // Never above the floor.
        let long = Some(Duration::from_secs(60));
        assert_eq!(condemn_wait(FLOOR, long, true), FLOOR);
    }

    fn status(listed: u64, held: u64) -> lunix_iface::gc::GcStatusSnapshot {
        lunix_iface::gc::GcStatusSnapshot {
            condemned_segments: listed,
            condemned_segments_held: held,
            ..Default::default()
        }
    }

    #[test]
    fn segments_held_for_a_full_do_not_count_as_waiting_for_time() {
        assert!(
            time_frees_a_segment(&status(3, 2)),
            "one waits on its grace"
        );
        assert!(!time_frees_a_segment(&status(3, 3)), "all wait for a FULL");
        assert!(!time_frees_a_segment(&status(0, 0)), "none listed");
        // Control: the old test (listed at all) would say yes for 3/3.
        assert!(status(3, 3).condemned_segments > 0);
    }

    #[test]
    fn without_it_the_back_off_keeps_the_floor() {
        // Key off, pressure normal, or only packs, runs and commits listed.
        assert_eq!(condemn_wait(FLOOR, None, true), FLOOR);
        assert_eq!(condemn_wait(FLOOR, SHORT, false), FLOOR);
        assert_eq!(condemn_wait(FLOOR, None, false), FLOOR);
    }
}
