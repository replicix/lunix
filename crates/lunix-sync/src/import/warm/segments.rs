//! Step 2: absorb the footers of the segments the import named (M4, M5).
//!
//! `todo = (manifest.absorb ∪ the segments the local window names) − covered`.
//! The footers are collected until their entries fill one run block (or the
//! batch holds [`ABSORB_MAX_FOOTERS`] footers, or the list is done), then one
//! `absorb` call writes one run: never one run per footer (ruling 1). The
//! memory held is one batch of footers. No segment is listed in the bucket
//! and none is dropped here (ruling 2): a footer the bucket no longer holds is
//! `Corrupt` and the volume stays lazy.

use std::collections::{BTreeSet, VecDeque};

use lunix_format::commit::Commit;
use lunix_format::index_run::ENTRIES_PER_BLOCK;
use lunix_format::segment::FooterBody;
use lunix_format::{CommitSeq, SegId};
use lunix_iface::index::ABSORB_MAX_FOOTERS;
use lunix_iface::{Error, ErrorKind};

use super::{halt_index, Halt, Retry, Step, WarmPhase, WarmStop, Worker};

/// The segments still to absorb in this pass, and the ones this warmer has
/// absorbed already. A segment whose entries were all superseded by a run
/// leaves the manifest's list without being covered by a run, so the window
/// would name it again; `done` is what ends that.
///
/// `done` is a per-thread cache, not a durable fact: a new warmer starts with
/// it empty and reads those footers once more (a fully superseded segment of
/// the window, once per warmer). It is cleared only when `finish_lazy`
/// retries (it found work the index still counts), so a stale entry can never
/// hold a retry loop if something adds to the manifest's list under a live
/// warmer.
#[derive(Default)]
pub(super) struct Todo {
    queue: Option<VecDeque<SegId>>,
    done: BTreeSet<SegId>,
}

impl Todo {
    /// Drops the queue (a step failed: the list is derived again).
    pub(super) fn forget(&mut self) {
        self.queue = None;
    }

    /// Drops what this thread remembers having absorbed (the lazy state
    /// changed under it, or may have been lost: derive everything again).
    pub(super) fn forget_done(&mut self) {
        self.done.clear();
    }
}

/// How an error reading or checking the footer of `seg` ends the step.
fn footer_halt(seg: SegId, e: &Error) -> Halt {
    match e.kind() {
        ErrorKind::NotFound | ErrorKind::Corrupt | ErrorKind::Auth => {
            Halt::Stop(WarmStop::FooterCorrupt(seg))
        }
        ErrorKind::Io | ErrorKind::Busy | ErrorKind::Refused => Halt::Retry(Retry::Io),
        ErrorKind::NoSpace => Halt::Retry(Retry::Space),
        ErrorKind::Closed => Halt::Stop(WarmStop::Closed),
        // Anything else, a kind added later too, fails closed.
        kind => Halt::Stop(WarmStop::Failed(kind)),
    }
}

impl Worker {
    /// Absorbs one batch. `false` when nothing is left to absorb.
    pub(super) fn absorb_some(&self, todo: &mut Todo) -> Step<bool> {
        self.set(|s| s.phase = WarmPhase::Segments);
        if todo.queue.as_ref().is_none_or(VecDeque::is_empty) {
            let list = self.derive(&todo.done)?;
            self.set(|s| s.segs_total = s.segs_total.max(s.segs_done + list.len()));
            if list.is_empty() {
                todo.queue = None;
                return Ok(false);
            }
            todo.queue = Some(list);
        }
        let Some(queue) = todo.queue.as_mut() else {
            return Ok(false);
        };
        let mut batch: Vec<(SegId, FooterBody)> = Vec::new();
        let mut entries = 0usize;
        let mut cut_short = None;
        while let Some(&seg) = queue.front() {
            if batch.len() >= ABSORB_MAX_FOOTERS || entries >= ENTRIES_PER_BLOCK {
                break;
            }
            if let Err(h) = self.gate() {
                cut_short = Some(h);
                break;
            }
            match self.footer(seg) {
                Ok(fb) => {
                    entries = entries.saturating_add(fb.entries.len());
                    batch.push((seg, fb));
                    queue.pop_front();
                }
                Err(h) => {
                    cut_short = Some(h);
                    break;
                }
            }
        }
        // What was collected is absorbed even when a later footer failed:
        // that is progress the next pass need not repeat.
        if !batch.is_empty() {
            let first = batch.first().map(|(s, _)| *s);
            self.deps.index.absorb(&batch).map_err(|e| match first {
                Some(seg) if e.kind() == ErrorKind::Corrupt => footer_halt(seg, &e),
                _ => halt_index(e),
            })?;
            todo.done.extend(batch.iter().map(|(s, _)| *s));
            self.set(|s| s.segs_done += batch.len());
        }
        match cut_short {
            Some(h) => Err(h),
            None => Ok(true),
        }
    }

    /// The footer of `seg`, and its object id checked against the segment.
    fn footer(&self, seg: SegId) -> Step<FooterBody> {
        let fb = self
            .deps
            .footers
            .segment_footer(seg)
            .map_err(|e| footer_halt(seg, &e))?;
        if fb.object_id != seg {
            // A footer that is another segment's: corrupt, never absorbed.
            return Err(Halt::Stop(WarmStop::FooterCorrupt(seg)));
        }
        Ok(fb)
    }

    /// The segments to absorb now, ascending.
    fn derive(&self, done: &BTreeSet<SegId>) -> Step<VecDeque<SegId>> {
        let window = self.window_segments()?;
        let todo = self.deps.index.absorb_todo(&window).map_err(halt_index)?;
        Ok(todo.into_iter().filter(|s| !done.contains(s)).collect())
    }

    /// The segments the local window's FULLs introduce. The window is what
    /// `recover` calls the retained chain: the commits from the newest FULL's
    /// `chain_floor` to the tip. Older commits that local GC has not removed
    /// (it is off while lazy) or that a reconcile left below the window name
    /// segments the bucket may no longer hold; the FULLs that left the window
    /// are covered by the manifest's list (imported) or by the persist that
    /// follows an own FULL (N13).
    fn window_segments(&self) -> Step<Vec<SegId>> {
        let commits = &self.deps.commits;
        let infos = commits.list().map_err(halt_index)?;
        let mut out = BTreeSet::new();
        // Newest first, until the commits below the floor of the newest FULL.
        let mut floor: Option<CommitSeq> = None;
        for info in infos.iter().rev() {
            if floor.is_some_and(|f| info.seq < f) {
                break;
            }
            let bytes = commits.get(info.seq).map_err(halt_index)?;
            // A commit that does not open is a damaged volume, not a reason
            // to guess a window.
            let commit = self
                .deps
                .codec
                .open_commit(info.seq, &bytes)
                .map_err(|e| Halt::Stop(WarmStop::Failed(e.kind())))?;
            if let Commit::Full(full) = commit {
                floor.get_or_insert(full.chain_floor);
                out.extend(full.new_segments.iter().copied());
            }
        }
        Ok(out.into_iter().collect())
    }
}
