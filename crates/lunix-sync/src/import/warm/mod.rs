//! Index warming: after an import the index is lazy (§7). The warmer fetches
//! the pending index runs from the bucket, absorbs the footers of the segments
//! the import named as runs, and then ends the lazy state so garbage
//! collection can run.
//!
//! | file | what |
//! |---|---|
//! | `runs` | step 1: the pending runs, one `adopt_run` each |
//! | `segments` | step 2: footers in batches, one `absorb` per batch |
//! | `finish` | step 4: `finish_lazy` |
//!
//! One plain thread, a stop flag, joined on drop. Level-triggered: every step
//! re-derives what is left from the index's own durable state, so a restart,
//! a crash or a retry needs no memory of what was done. The warmer never
//! blocks the queue thread (it shares no lock with it beyond the index's own
//! short ones) and gives way to space pressure: a reservation the gate
//! declines is retried later, never forced.
//!
//! # What ends the thread
//!
//! Only the owner's `Fenced` state, a close of the warmer, a run that fails
//! its checks or is gone from the bucket ([`WarmStop::RunCorrupt`]), a footer
//! the bucket no longer holds or that fails its checks
//! ([`WarmStop::FooterCorrupt`], a 404 of a segment the chain names is
//! `Corrupt`: the volume stays lazy) and a failure that is none of the
//! transient kinds ([`WarmStop::Failed`], fail closed). `NoSpace` and
//! transient I/O retry for the life of the attach, one [`WAIT_SLICE`] apart.
//! `Fencing` and `Claiming` pause: nothing is fetched until the lease is
//! `Live` again (N9).

mod finish;
mod runs;
mod segments;

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;

use lunix_format::{RunId, SegId, VolumeUuid};
use lunix_iface::clock::Clock;
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::space::SpaceGate;
use lunix_iface::store::{CommitStore, SegmentFooters};
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, ErrorKind};
use lunix_s3::Backend;

use crate::publish::WAIT_SLICE;

/// Every crash point of the warmer, in protocol order.
pub const WARM_POINTS: &[&str] = &["warm.after_run", "warm.after_absorb", "warm.after_finish"];

/// A test hook at each durable step, as [`crate::import::ImportPoints`] is for
/// an import. `Err` ends the thread at once, as if the process had been killed
/// there ([`WarmStop::Point`]).
pub trait WarmPoints: Send + Sync {
    /// Called at the named point.
    ///
    /// # Errors
    /// Whatever the injected fault is.
    fn hit(&self, name: &'static str) -> Result<(), Error>;
}

/// The hook of a real run: never fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoWarmPoints;

impl WarmPoints for NoWarmPoints {
    fn hit(&self, _name: &'static str) -> Result<(), Error> {
        Ok(())
    }
}

/// A crash point: the process-level `crashpoint!` (compiled out unless the
/// `crashpoints` feature is on), then the test hook.
macro_rules! warm_point {
    ($w:expr, $name:literal) => {{
        lunix_iface::crashpoint!($name);
        $w.hook($name)
    }};
}

/// What the warmer works with. Every field is a seam the engine already
/// owns; the warmer holds clones for its own life.
pub struct WarmDeps {
    /// The volume's index (lazy after an import).
    pub index: Arc<dyn ChunkIndex>,
    /// The bucket, not scoped to a volume.
    pub backend: Backend,
    /// The volume.
    pub volume: VolumeUuid,
    /// Footers of segments, local or in the bucket (the tier).
    pub footers: Arc<dyn SegmentFooters + Send + Sync>,
    /// The space ledger. The warmer reserves under `SpaceKind::Index`.
    pub space: Arc<dyn SpaceGate>,
    /// The lease state.
    pub authority: Arc<dyn AuthorityState>,
    /// The volume's local commits: their FULLs name the window's segments.
    pub commits: Arc<dyn CommitStore>,
    /// Opens those commits.
    pub codec: Arc<dyn lunix_iface::crypto::CommitCodec>,
    /// The clock the pacing sleeps on.
    pub clock: Arc<dyn Clock>,
    /// The crash-point hook (a real run: [`crate::import::NoWarmPoints`]).
    pub points: Arc<dyn WarmPoints>,
}

impl fmt::Debug for WarmDeps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WarmDeps")
            .field("volume", &self.volume)
            .finish_non_exhaustive()
    }
}

/// Why the warmer ended for good.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WarmStop {
    /// Another epoch took the lease.
    Fenced,
    /// The run is gone from the bucket or fails a check. The volume stays
    /// lazy.
    RunCorrupt(RunId),
    /// The footer of a segment the chain names is gone from the bucket or
    /// fails a check (a 404 is `Corrupt`, G16). The volume stays lazy.
    FooterCorrupt(SegId),
    /// The warmer was told to stop (detach, quiesce) or the index closed.
    Closed,
    /// A failure that is not a transient kind: fail closed.
    Failed(ErrorKind),
    /// A test hook ended the thread at a crash point, as a kill would.
    Point(&'static str),
}

impl fmt::Display for WarmStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fenced => f.write_str("fenced"),
            Self::RunCorrupt(id) => write!(f, "index run {id:?} is corrupt or gone"),
            Self::FooterCorrupt(seg) => write!(f, "footer of segment {seg:?} is corrupt or gone"),
            Self::Closed => f.write_str("closed"),
            Self::Failed(kind) => write!(f, "failed: {kind:?}"),
            Self::Point(name) => write!(f, "stopped at {name}"),
        }
    }
}

/// Why the warmer is waiting to try again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Retry {
    /// The gate declined the run's reservation, or the disk is full.
    Space,
    /// A bucket or a local read failed in a way that may pass.
    Io,
}

/// Where the warmer is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WarmPhase {
    /// Fetching the pending runs.
    Runs,
    /// Absorbing segment footers.
    Segments,
    /// Ending the lazy state.
    Finishing,
    /// The index is complete.
    Done,
    /// The lease is not `Live`: nothing is fetched.
    Paused,
    /// Ended for good.
    Stopped(WarmStop),
}

/// What `lunix status` prints about the warm.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WarmStatus {
    /// Where it is.
    pub phase: WarmPhase,
    /// Runs installed by this warmer.
    pub runs_done: usize,
    /// Runs it had to install, as far as it knows.
    pub runs_total: usize,
    /// Segments absorbed by this warmer.
    pub segs_done: usize,
    /// Segments it had to absorb, as far as it knows.
    pub segs_total: usize,
    /// Set while the last step failed in a way that is retried.
    pub retrying: Option<Retry>,
}

impl fmt::Display for WarmStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.phase {
            WarmPhase::Done => f.write_str("index: complete"),
            WarmPhase::Stopped(why) => write!(
                f,
                "index: warming {}/{}, stopped: {why}",
                self.runs_done + self.segs_done,
                self.runs_total + self.segs_total
            ),
            _ => write!(
                f,
                "index: warming {}/{}",
                self.runs_done + self.segs_done,
                self.runs_total + self.segs_total
            ),
        }
    }
}

/// How one step ended without finishing.
enum Halt {
    /// The thread ends.
    Stop(WarmStop),
    /// Try again after a pause, re-deriving the work.
    Retry(Retry),
}

type Step<T = ()> = Result<T, Halt>;

/// The thread's shared view.
struct Shared {
    /// Set by `stop` and by drop. Release/Acquire: it carries no other data;
    /// the status mutex orders everything else.
    stop: AtomicBool,
    status: Mutex<WarmStatus>,
}

pub(super) fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic elsewhere must not hide the status.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The warmer: one thread, joined on drop.
#[derive(Debug)]
pub struct Warmer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shared").finish_non_exhaustive()
    }
}

impl Warmer {
    /// Starts the warm of `deps.index`. An index that is already complete
    /// ends at once with [`WarmPhase::Done`].
    ///
    /// # Errors
    /// `Io` when the thread cannot be spawned.
    pub fn start(deps: WarmDeps) -> lunix_iface::Result<Self> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            status: Mutex::new(WarmStatus {
                phase: WarmPhase::Runs,
                runs_done: 0,
                runs_total: 0,
                segs_done: 0,
                segs_total: 0,
                retrying: None,
            }),
        });
        let worker = Worker {
            deps,
            shared: shared.clone(),
            checked: Mutex::new(None),
        };
        let thread = std::thread::Builder::new()
            .name("lunix-warm".into())
            .spawn(move || worker.run())
            .map_err(Error::Io)?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// The current status.
    pub fn status(&self) -> WarmStatus {
        *locked(&self.shared.status)
    }

    /// Asks the thread to stop without waiting for it: it notices before the
    /// next range of a run it is fetching, and within one [`WAIT_SLICE`]
    /// otherwise. [`stop`](Self::stop) or a drop then joins.
    pub fn signal_stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
    }

    /// Asks the thread to stop and joins it. The thread notices within one
    /// [`WAIT_SLICE`], before the next range of a run it is fetching, or at
    /// the end of the one bucket call it is in (bounded by the backend's call
    /// cap).
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.join();
    }

    /// Waits until the thread has ended by itself (it is done, or stopped for
    /// good) and returns the final status. Never returns while it retries.
    pub fn wait(mut self) -> WarmStatus {
        self.join();
        self.status()
    }

    fn join(&mut self) {
        if let Some(t) = self.thread.take() {
            if t.join().is_err() {
                tracing::error!("the index warmer panicked");
            }
        }
    }
}

impl Drop for Warmer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The thread's state.
struct Worker {
    deps: WarmDeps,
    shared: Arc<Shared>,
    /// The run whose length a HEAD and its trailer already confirmed.
    checked: Mutex<Option<(RunId, u64)>>,
}

impl Worker {
    fn run(self) {
        let end = self.drive();
        let phase = match end {
            None => WarmPhase::Done,
            Some(why) => WarmPhase::Stopped(why),
        };
        match end {
            None => tracing::info!(volume = ?self.deps.volume, "the index is complete"),
            Some(WarmStop::Closed) => {
                tracing::info!(volume = ?self.deps.volume, "the index warmer was closed")
            }
            // The event: the volume stays lazy, so GC stays off.
            Some(why) => {
                tracing::error!(volume = ?self.deps.volume, %why, "the index warmer stopped; the volume stays lazy")
            }
        }
        self.set(|s| {
            s.phase = phase;
            s.retrying = None;
        });
    }

    /// Runs steps until the index is complete (`None`) or one ends the thread.
    fn drive(&self) -> Option<WarmStop> {
        let mut todo = segments::Todo::default();
        loop {
            match self.step(&mut todo) {
                Ok(true) => return None,
                Ok(false) => self.set(|s| s.retrying = None),
                Err(Halt::Stop(why)) => return Some(why),
                Err(Halt::Retry(why)) => {
                    // The batch in hand may be stale after a failure.
                    todo.forget();
                    let first = self.status().retrying != Some(why);
                    self.set(|s| s.retrying = Some(why));
                    if first {
                        tracing::warn!(volume = ?self.deps.volume, ?why, "the index warmer retries");
                    }
                    self.deps.clock.sleep(WAIT_SLICE);
                }
            }
        }
    }

    /// One unit of work; `true` when the index is complete.
    fn step(&self, todo: &mut segments::Todo) -> Step<bool> {
        self.gate()?;
        if self.deps.index.mode() == IndexMode::Complete {
            return Ok(true);
        }
        let pending = self.deps.index.pending_runs().map_err(halt_index)?;
        self.set(|s| s.runs_total = s.runs_total.max(s.runs_done + pending.len()));
        if let Some(&id) = pending.first() {
            self.set(|s| s.phase = WarmPhase::Runs);
            self.fetch_run(id)?;
            warm_point!(self, "warm.after_run")?;
            return Ok(false);
        }
        if self.absorb_some(todo)? {
            warm_point!(self, "warm.after_absorb")?;
            return Ok(false);
        }
        if let Err(h) = self.finish() {
            // `finish_lazy` found work the index still counts: whatever this
            // thread remembers having absorbed is derived again.
            if matches!(h, Halt::Retry(_)) {
                todo.forget_done();
            }
            return Err(h);
        }
        warm_point!(self, "warm.after_finish")?;
        Ok(true)
    }

    /// The stop flag and the lease, before every unit of work. A paused
    /// warmer sleeps here and comes back level-triggered.
    fn gate(&self) -> Step {
        loop {
            if self.shared.stop.load(Ordering::Acquire) {
                return Err(Halt::Stop(WarmStop::Closed));
            }
            match self.deps.authority.fence() {
                FenceState::Live => return Ok(()),
                FenceState::Fenced => return Err(Halt::Stop(WarmStop::Fenced)),
                FenceState::Claiming | FenceState::Fencing { .. } => {
                    self.set(|s| s.phase = WarmPhase::Paused);
                    self.deps.clock.sleep(WAIT_SLICE);
                }
            }
        }
    }

    /// The test hook of a crash point; its `Err` is the process death.
    fn hook(&self, name: &'static str) -> Step {
        self.deps
            .points
            .hit(name)
            .map_err(|_| Halt::Stop(WarmStop::Point(name)))
    }

    fn status(&self) -> WarmStatus {
        *locked(&self.shared.status)
    }

    fn set(&self, f: impl FnOnce(&mut WarmStatus)) {
        f(&mut locked(&self.shared.status));
    }
}

/// An error of the index itself (not of a run or a footer).
fn halt_index(e: Error) -> Halt {
    match e.kind() {
        ErrorKind::Io | ErrorKind::Busy => Halt::Retry(Retry::Io),
        ErrorKind::NoSpace => Halt::Retry(Retry::Space),
        ErrorKind::Closed => Halt::Stop(WarmStop::Closed),
        kind => Halt::Stop(WarmStop::Failed(kind)),
    }
}
