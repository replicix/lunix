//! The copy's holds (C7): what keeps the objects of the local chain alive
//! while they are uploaded, and the figures that say what that costs.
//!
//! The publisher's own pins start empty at a live flip (finding F-2): the
//! local rollback floor sits at the tip, so `Publisher::open` skips every
//! commit at or below it. [`HoldPins`] is therefore the only protection of the
//! window `[window_lo ..= tip]` until the publisher's pins take over. It is a
//! [`PinSource`], level-triggered: every call reads the local commit store and
//! returns one [`PinKind::Unpublished`] root per local **FULL** in the window
//! (never a control commit, GC refuses those), so a FULL cut during the copy is
//! covered the moment it exists and nothing is installed per commit. The merge
//! of index runs consults the same source, so merged-away runs stay too.
//!
//! # The window
//!
//! `window_lo` is `u64::MAX` while inert (N-1). The first round lowers it to
//! the chain floor of the local tip (the first lowering is the only one); every
//! later round only raises it to the chain floor of the then tip (D2, sliding
//! window: the objects of commits that fell out of the window are not part of
//! the final chain, so their pins end and what was uploaded for them is an
//! orphan the remote GC deletes). The new value is written to the intent
//! (`Copying{window_lo}`, `fdatasync`ed) **before** it takes effect in memory,
//! for the lowering and the raise alike: a crash then restarts with pins that
//! cover at least what the process had.
//!
//! # The live signal
//!
//! [`HoldPins::exec_guard`] says "a copy or barrier executes now": the stack's
//! `run_add` takes it for a session that has not passed the point of no return
//! and its `Drop` ends it (error, refusal, panic, shutdown). The collector reads
//! it through [`PinSource::add_generation`] at each delete's judgement and keeps
//! the segments a root hints while it holds; a parked or resumed session, which
//! rebuilds these pins from the intent, does not set it. The generation moves
//! with every change of the roots (the window slides, the barrier bounds it), so
//! a mark that began before such a change is told apart from one that did not.
//!
//! From the barrier on the window is bounded above by the intent's `tip_n`
//! (S-8): a FULL cut after the mark is not pinned (the barrier's hold keeps
//! cuts out anyway, and the publisher's pins cover what follows).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use lunix_format::commit::Commit;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::space::{SpaceGate, ThrottleState};
use lunix_iface::store::{CommitStore, PinKind, PinRoot, PinSource};

use super::error::AddError;

/// The inert window: no commit is pinned.
pub const INERT: u64 = u64::MAX;

/// `Unpublished` roots for the local FULLs of the copy window.
pub struct HoldPins {
    commits: Arc<dyn CommitStore>,
    codec: Arc<dyn CommitCodec>,
    window_lo: AtomicU64,
    /// Inclusive upper bound, `u64::MAX` before the barrier fixed `tip_n`.
    window_hi: AtomicU64,
    /// A copy or barrier executes now ([`ExecGuard`]).
    exec: AtomicBool,
    /// Moves after every change of what the roots are or whether an add
    /// executes. Always stored **after** the change it announces: a mark that
    /// read the roots before the change read the older value (SeqCst).
    generation: AtomicU64,
}

impl std::fmt::Debug for HoldPins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HoldPins")
            .field("window_lo", &self.window_lo())
            .field("window_hi", &self.window_hi.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl HoldPins {
    /// Holds for the window that starts at `window_lo` (the intent's value;
    /// [`INERT`] for a start). Built before the engine opens, so the first GC
    /// pass and the first index merge see it.
    pub fn new(commits: Arc<dyn CommitStore>, codec: Arc<dyn CommitCodec>, window_lo: u64) -> Self {
        Self {
            commits,
            codec,
            window_lo: AtomicU64::new(window_lo),
            window_hi: AtomicU64::new(u64::MAX),
            exec: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        }
    }

    fn moved(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Says a copy or barrier executes until the guard drops. Taken by the
    /// session's driver, never by a parked or resumed one.
    #[must_use = "the signal ends when the guard drops"]
    pub fn exec_guard(self: &Arc<Self>) -> ExecGuard {
        self.exec.store(true, Ordering::SeqCst);
        self.moved();
        ExecGuard {
            holds: Arc::clone(self),
        }
    }

    /// The lowest commit pinned ([`INERT`]: none).
    pub fn window_lo(&self) -> u64 {
        self.window_lo.load(Ordering::SeqCst)
    }

    /// Bounds the window above by the barrier's tip (S-8).
    pub fn bound_to(&self, tip_n: u64) {
        self.window_hi.store(tip_n, Ordering::SeqCst);
        self.moved();
    }

    /// Lifts the bound: the barrier was abandoned and the copy goes on.
    pub fn unbound(&self) {
        self.window_hi.store(u64::MAX, Ordering::SeqCst);
        self.moved();
    }

    /// The highest commit pinned (`u64::MAX`: no bound yet).
    pub fn window_hi(&self) -> u64 {
        self.window_hi.load(Ordering::SeqCst)
    }

    /// Moves the window to start at `to`: the first call lowers it from
    /// [`INERT`], every later one only raises it, and a smaller or equal value
    /// changes nothing. `persist(to)` makes the value durable (the intent) and
    /// runs **before** the memory changes; if it fails nothing changes.
    /// Returns whether the window moved.
    ///
    /// # Errors
    /// Whatever `persist` returns.
    pub fn slide(
        &self,
        to: u64,
        persist: impl FnOnce(u64) -> Result<(), AddError>,
    ) -> Result<bool, AddError> {
        let cur = self.window_lo.load(Ordering::SeqCst);
        if cur != INERT && to <= cur {
            return Ok(false);
        }
        if cur == INERT && to == INERT {
            return Ok(false);
        }
        persist(to)?;
        self.window_lo.store(to, Ordering::SeqCst);
        self.moved();
        Ok(true)
    }
}

impl PinSource for HoldPins {
    fn roots(&self) -> lunix_iface::Result<Vec<PinRoot>> {
        let lo = self.window_lo.load(Ordering::SeqCst);
        if lo == INERT {
            return Ok(Vec::new());
        }
        let hi = self.window_hi.load(Ordering::SeqCst);
        let mut out = Vec::new();
        for info in self.commits.list()? {
            if info.seq.0 < lo || info.seq.0 > hi {
                continue;
            }
            // A commit that vanished between the list and the read was
            // deleted below the chain floor: it is no longer a root, but any
            // other error stops the caller (GC must not run past a pin it
            // cannot read).
            let bytes = match self.commits.get(info.seq) {
                Ok(b) => b,
                Err(lunix_iface::Error::NotFound { .. }) => continue,
                Err(e) => return Err(e),
            };
            if matches!(self.codec.open_commit(info.seq, &bytes)?, Commit::Full(_)) {
                out.push(PinRoot {
                    kind: PinKind::Unpublished,
                    name: info.seq.to_string(),
                    commit_seq: info.seq,
                    deadline: None,
                });
            }
        }
        Ok(out)
    }

    fn add_generation(&self) -> Option<u64> {
        // The flag first: a guard that dropped in between answers `None`.
        self.exec
            .load(Ordering::SeqCst)
            .then(|| self.generation.load(Ordering::SeqCst))
    }
}

/// "A copy or barrier executes now" for as long as it lives.
#[derive(Debug)]
#[must_use = "the signal ends when the guard drops"]
pub struct ExecGuard {
    holds: Arc<HoldPins>,
}

impl Drop for ExecGuard {
    fn drop(&mut self) {
        self.holds.exec.store(false, Ordering::SeqCst);
        self.holds.moved();
    }
}

/// The largest figure of bytes the holds kept alive beyond the retained roots.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct HeldPeak(u64);

impl HeldPeak {
    /// Starts from a figure an earlier process wrote to the intent.
    pub fn resume(peak: u64) -> Self {
        Self(peak)
    }

    /// One round's measure: the live set marked before the window slid, minus
    /// the one marked after it (two marks per round). Returns the peak so far.
    pub fn record(&mut self, before_slide: u64, after_slide: u64) -> u64 {
        self.0 = self.0.max(before_slide.saturating_sub(after_slide));
        self.0
    }

    /// The peak.
    pub fn bytes(&self) -> u64 {
        self.0
    }
}

/// The space rule of the copy: the holds must not drive the ladder, so the add
/// starts only while the gate is `Open` (preflight) and **stops** when it
/// leaves `Open` (S-10: an ENOSPC under a long hold is the volume's, not the
/// copy's to cause).
///
/// # Errors
/// [`AddError::SpaceNotOpen`] with the state read.
pub fn check_space(space: &dyn SpaceGate) -> Result<(), AddError> {
    let state = space.snapshot().throttle.state;
    if state == ThrottleState::Open {
        Ok(())
    } else {
        Err(AddError::SpaceNotOpen { state })
    }
}
