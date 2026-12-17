//! The remote half's stop, the detach flow and the quiesce of a backend
//! volume (M16 run D, design 3.2 and 3.5).
//!
//! [`RemoteEngine`] is what `start_ublk` gets for a backend volume: the engine
//! behind a decorator whose `quiesce()` is the one place the remote half
//! stops. It runs in two phases around the engine's own final cut:
//!
//! * [`RemoteShared::pre_release`] first, in **both** modes: every user of the
//!   bucket that could still send a DELETE or evict is stopped and proven idle
//!   (the steps registered with [`RemoteShared::add_pre_release_step`]; the
//!   reaper, evictor and remote driver of later runs register theirs). After
//!   it ran idle nothing in the process can delete or evict.
//! * [`RemoteShared::post`] last: the publisher, the renewer and the tier.
//!
//! The mode cell decides what runs between them. It defaults to
//! [`DetachMode::Quiesce`] (the SIGTERM path: a local final commit, a short
//! best-effort publish drain, **no release**); the daemon sets
//! [`DetachMode::Detach`] only after `TRY_STOP_DEV` succeeded, so a detach that
//! answered `Busy` and a later SIGTERM never reach the release path.
//!
//! **Nothing releases except [`PubLink::release`]**, which the engine calls
//! only after the final FULL covers the journal and is on the authority, and
//! which answers `Err` (the lease is left to expire) unless `pre_release`
//! proved the half idle, the release was asked for, and no watchdog gave the
//! detach up. A quiesce timeout never releases.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lunix_cache::evict::Evictor;
use lunix_cache::tier::TieredSegments;
use lunix_engine::{DetachLink, DetachOptions, DetachOutcome, Drained, Engine, ExpireReason};
use lunix_iface::block::{
    BlockEngine, Completer, IoOp, IoRequest, QueueConfig, QueueHandler, ResizeHook,
};
use lunix_iface::clock::Clock;
use lunix_iface::ctl::DetachBody;
use lunix_iface::space::PressureLevel;
use lunix_iface::stats::EngineStats;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, Result};
use lunix_sync::lease::{Authority, Released};
use lunix_sync::publish::{PublishStatus, Publisher};
use lunix_sync::reap::switch::SwitchHalf;
use lunix_sync::reconcile::{drain_sliced, DrainCtl, SlicedDrain, LEASE_CALL_CAP_MAX};

use crate::config::DaemonConfig;
use crate::lock;

use super::evict::ReadaheadHandle;
use super::status::{CompareDesk, ScanDesk, StatusCell};
use super::VolumeStack;

/// The bounds of the stop, the detach and the quiesce, from `lunixd.toml`.
#[derive(Clone, Debug)]
pub struct DetachSettings {
    /// `detach_publish_timeout_ms`: the publish drain of a detach.
    pub publish_bound: Duration,
    /// `detach_drain_probe_ms`: how often the stall watchdog looks.
    pub drain_probe: Duration,
    /// `remote_stop_bound_ms`: the whole `pre_release` of a detach.
    pub stop_bound: Duration,
    /// `quiesce_publish_ms`: the best-effort drain at a quiesce, 0 = off.
    pub quiesce_publish: Duration,
    /// `quiesce_timeout_ms`: what a quiesce has in all.
    pub quiesce_timeout: Duration,
    /// `remote_stop_join_ms`: the bound of each join of `post` (the
    /// publisher, the renewer, the tier).
    pub stop_join: Duration,
    /// `attach_poll_ms`: the slice of every drain (a cancel waits one).
    pub poll: Duration,
}

impl Default for DetachSettings {
    fn default() -> Self {
        Self::from_config(&DaemonConfig::default())
    }
}

impl DetachSettings {
    /// The settings of a daemon configuration.
    #[must_use]
    pub fn from_config(cfg: &DaemonConfig) -> Self {
        Self {
            publish_bound: cfg.remote.detach_publish_timeout,
            drain_probe: cfg.remote.detach_drain_probe,
            stop_bound: cfg.remote.remote_stop_bound,
            quiesce_publish: cfg.remote.quiesce_publish,
            quiesce_timeout: cfg.quiesce_timeout,
            stop_join: cfg.remote.remote_stop_join,
            poll: cfg.remote.attach_poll,
        }
    }
}

const RUNNING: u8 = 0;
const RELEASING: u8 = 1;
const ABANDONED: u8 = 2;

/// What a watchdog's [`RemoteShared::abandon`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Abandon {
    /// The quiesce is given up: it never releases.
    Abandoned,
    /// The helper had already started the release: it may land, and the
    /// helper's own answer (`RemoteShared::wait_finished`) is the real outcome.
    ReleaseInFlight,
}

/// What the engine's `quiesce()` does after `pre_release`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetachMode {
    /// SIGTERM, upgrade, or a detach that has not passed `TRY_STOP_DEV`: the
    /// local final commit, a best-effort publish drain, no release.
    Quiesce,
    /// A detach past `TRY_STOP_DEV`.
    Detach {
        /// How long the final commit may take to reach the bucket; `None` is
        /// `--no-wait`: publish nothing, release nothing.
        publish_bound: Option<Duration>,
        /// The operator asked for the lease to be released.
        release: bool,
    },
}

/// How a pre-release step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepEnd {
    /// The part is stopped and cannot send a bucket write or evict any more.
    Idle,
    /// It could not be proven stopped within its bound.
    NotIdle,
}

/// The pre-release registry ran already: no step can be added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the pre-release steps already ran")]
pub struct RegistryClosed;

/// The stops of `pre_release`, in the order they run (review runF: an
/// explicit order, never the order of registration). The driver goes first so
/// nothing new is armed, the readahead and the warmer next (they hold tier
/// clones), the reaper before the evictor so its last results reach the
/// collector, and the evictor last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StopStage {
    /// The remote driver thread.
    Driver,
    /// The readahead pump.
    Readahead,
    /// The cache warmer.
    Warmer,
    /// The reaper (bucket DELETEs).
    Reaper,
    /// The evictor.
    Evictor,
}

impl StopStage {
    const fn name(self) -> &'static str {
        match self {
            Self::Driver => "driver",
            Self::Readahead => "readahead",
            Self::Warmer => "warmer",
            Self::Reaper => "reaper",
            Self::Evictor => "evictor",
        }
    }
}

/// One stop of `pre_release`; the argument is what is left of the bound.
pub type PreReleaseStep = Box<dyn FnOnce(Duration) -> StepEnd + Send>;

/// The joins of [`RemoteShared::post`]: the retired half, the publisher, the
/// renewer and the tier. Each has `remote_stop_join_ms`, so a quiesce reserves
/// `JOINS * stop_join` for them.
const JOINS: u32 = crate::config::POST_JOINS;

/// What `pre_release` may use: `stop_bound`, and in a quiesce also only what
/// the quiesce has left once the local final commit, its best-effort publish
/// drain, the joins of `post` and the slack between the stages took their
/// share (review 55 S5, final S2, bfix S1).
#[must_use]
pub fn pre_release_bound(mode: DetachMode, s: &DetachSettings) -> Duration {
    match mode {
        DetachMode::Quiesce => {
            let joins = s.stop_join.saturating_mul(JOINS);
            s.stop_bound.min(
                s.quiesce_timeout
                    .saturating_sub(crate::config::QUIESCE_COMMIT)
                    .saturating_sub(s.quiesce_publish)
                    .saturating_sub(joins)
                    .saturating_sub(crate::config::QUIESCE_SLACK),
            )
        }
        DetachMode::Detach { .. } => s.stop_bound,
    }
}

/// What the best-effort publish drain of a quiesce may take once `elapsed` of
/// the quiesce is gone: `quiesce_publish`, and never more than what the
/// watchdog has left after the joins of `post` and the slack, so a stop that
/// ran long in `pre_release` or in the final commit cannot push the drain and
/// the joins past `quiesce_timeout_ms`.
#[must_use]
pub fn quiesce_drain_bound(s: &DetachSettings, elapsed: Duration) -> Duration {
    s.quiesce_publish.min(
        s.quiesce_timeout
            .saturating_sub(elapsed)
            .saturating_sub(s.stop_join.saturating_mul(JOINS))
            .saturating_sub(crate::config::QUIESCE_SLACK),
    )
}

/// How long the tier's stop waits for its collector and the closures it
/// started, inside the tier's join of `join`: half. The slab checkpoint that
/// follows needs the other half; with the whole join given to the wait, a
/// collector that ends at the bound leaves the checkpoint no time and the
/// join is skipped with `LOCK` still held.
#[must_use]
pub fn tier_stop_share(join: Duration) -> Duration {
    join / 2
}

impl DetachSettings {
    /// The quiesce of a backend volume must fit its watchdog: the remote stop
    /// (at least one join of headroom), the final commit's reserve, the publish
    /// drain, every join of `post` and the slack between the stages
    /// ([`QUIESCE_SLACK`](crate::config::QUIESCE_SLACK)) all inside
    /// `quiesce_timeout_ms`, which must be above their sum. Asked at
    /// config load and again at every backend attach: a backend volume needs
    /// no `backend.<id>` key in the daemon's configuration, so the load-time
    /// check alone does not cover it.
    ///
    /// # Errors
    /// The sum does not leave room, or does not fit a `Duration`.
    pub fn check_quiesce_budget(&self) -> std::result::Result<(), String> {
        let sum = |parts: [Duration; 5]| {
            parts
                .into_iter()
                .try_fold(Duration::ZERO, Duration::checked_add)
                .ok_or_else(|| "the quiesce bounds do not add up to a duration".to_owned())
        };
        let joins = self
            .stop_join
            .checked_mul(JOINS)
            .ok_or_else(|| "the quiesce bounds do not add up to a duration".to_owned())?;
        let need = sum([
            self.quiesce_publish,
            crate::config::QUIESCE_COMMIT,
            joins,
            self.stop_join,
            crate::config::QUIESCE_SLACK,
        ])?;
        if need >= self.quiesce_timeout {
            return Err(format!(
                "quiesce_timeout_ms ({} ms) is not above quiesce_publish_ms + {JOINS} * remote_stop_join_ms + {} ms for the final commit + one remote_stop_join_ms of headroom for the remote stop + {} ms of slack ({} ms)",
                self.quiesce_timeout.as_millis(),
                crate::config::QUIESCE_COMMIT.as_millis(),
                crate::config::QUIESCE_SLACK.as_millis(),
                need.as_millis()
            ));
        }
        Ok(())
    }
}

/// A step of the stop a test can make panic (the daemon-tested panic path:
/// whatever panics, the volume ends `Detached` or locked with a reason, and
/// the answer is delivered).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopPoint {
    /// The engine's final cut (`detach_async`, or `quiesce` in a quiesce).
    Engine,
    /// One stop of `pre_release`.
    Stage(StopStage),
    /// The publisher's drop.
    Publisher,
    /// The tier's shutdown.
    Tier,
}

/// Delivers a "left to expire" answer when the detach helper unwinds before it
/// delivered its own: the slot would otherwise stay `Detaching` until a
/// restart (every retry answers `Busy`). The release state is untouched, so
/// nothing releases.
struct AnswerOnUnwind<'a>(&'a RemoteShared);

impl Drop for AnswerOnUnwind<'_> {
    fn drop(&mut self) {
        if !self.0.delivered.load(Ordering::SeqCst) {
            tracing::error!("detach: the helper ended abnormally; the lease is left to expire");
            self.0.deliver(DetachBody::LeftToExpire {
                reason: "the detach helper ended abnormally".to_owned(),
                unpublished_bytes: u64::MAX,
            });
        }
    }
}

/// Runs `f` and logs a panic instead of unwinding: a part of the stop that
/// panics must not take the parts behind it, nor the answer, with it.
fn guarded(what: &'static str, f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        tracing::error!(
            what,
            "a part of the stop panicked; the rest of the stop goes on"
        );
    }
}

/// Runs `join` on a helper thread and waits at most `bound` for it. A join
/// that passes the bound is logged once and skipped: the helper is left to
/// finish on its own, because the process or the slot ends anyway (every helper
/// holds the handle it joins, a tier or a store clone among them, so the
/// volume's LOCK stays taken and a re-attach fails closed). Returns whether the
/// join finished in time. When no helper thread can be had the join runs on
/// the caller's thread: dropping it unrun would skip the checkpoint, the
/// renewer's stop or the publisher's drop (review m16h S8).
pub(super) fn bounded_join(
    what: &'static str,
    bound: Duration,
    join: impl FnOnce() + Send + 'static,
) -> bool {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    // The closure waits in a slot a failed spawn leaves behind.
    let slot = Arc::new(Mutex::new(Some(join)));
    let theirs = Arc::clone(&slot);
    let spawned = spawn_join(what, move || {
        let taken = lock(&theirs).take();
        if let Some(join) = taken {
            join();
        }
        // The waiter may have given up: nothing is lost by a closed channel.
        let _ = tx.send(());
    });
    let helper = match spawned {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(what, error = %e, "no thread for a join: it runs on this thread");
            let taken = lock(&slot).take();
            if let Some(join) = taken {
                guarded(what, join);
            }
            return true;
        }
    };
    match rx.recv_timeout(bound) {
        Ok(()) => {
            if helper.join().is_err() {
                tracing::error!(what, "a join helper panicked");
            }
            true
        }
        // The helper unwound before it answered: what it held was dropped
        // there, so the join is over, but it did not end well.
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            tracing::error!(what, "a join helper panicked: the join is skipped");
            let _ = helper.join();
            false
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            tracing::warn!(
                what,
                bound_ms = u64::try_from(bound.as_millis()).unwrap_or(u64::MAX),
                "a join passed its bound: skipped"
            );
            false
        }
    }
}

// Test seam: the next `bounded_join` of the thread finds no thread to spawn.
#[cfg(test)]
thread_local! {
    static NO_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn spawn_join(
    what: &'static str,
    f: impl FnOnce() + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    #[cfg(test)]
    if NO_THREAD.with(|f| f.replace(false)) {
        return Err(std::io::Error::other("no thread (test)"));
    }
    std::thread::Builder::new()
        .name(format!("lunixd-join-{what}"))
        .spawn(f)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreState {
    NotRun,
    /// The steps are being run (the registry is closed).
    Running,
    Idle,
    NotIdle,
}

struct Pre {
    steps: Vec<(StopStage, PreReleaseStep)>,
    state: PreState,
}

/// What the engine's quiesce, the detach flow and the remote's drop share.
/// Held by [`super::Remote`] and by [`RemoteEngine`].
pub struct RemoteShared {
    authority: Authority,
    /// Dropped by `post`: the tier holds the volume's `LOCK` through its
    /// core, so no clone of it may outlive the stop.
    tier: Mutex<Option<TieredSegments>>,
    publisher: Mutex<Option<Arc<Publisher>>>,
    /// The publisher's repair port, taken when the publisher was built: the
    /// attach driver holds the publisher itself for its rounds, so the port is
    /// not looked up through it later.
    repair: Arc<dyn lunix_gc::remote::ports::RepairSink>,
    /// The remote half the collector was built with: unarmed until the remote
    /// driver arms it, unarmed again once the reaper's stop took it.
    half: Arc<SwitchHalf>,
    /// The reapers of the tenure (the driver adds, the reaper's stop walks).
    reapers: Arc<Mutex<Vec<Arc<lunix_sync::reap::Reaper>>>>,
    /// The evictor, once started; dropped by `post` before the tier stops
    /// (it holds a clone of the tier).
    evictor: Mutex<Option<Arc<Evictor>>>,
    /// The readahead observer of the queue handlers, once started.
    readahead: Mutex<Option<Arc<ReadaheadHandle>>>,
    /// Set once the attach succeeded: before it the driver owns the renewer
    /// across abandoned rounds.
    owns_lease: AtomicBool,
    settings: DetachSettings,
    /// True once the daemon is quiescing or exiting (a SIGTERM ends a detach
    /// drain at the next slice).
    cancel: Arc<dyn Fn() -> bool + Send + Sync>,
    clock: Arc<dyn Clock>,
    mode: Mutex<DetachMode>,
    pre: Mutex<Pre>,
    /// `RUNNING` until the helper starts the release (`RELEASING`) or a
    /// watchdog gives the quiesce up (`ABANDONED`); one compare-exchange
    /// decides which, so a given-up quiesce never releases and a release in
    /// flight is never reported as left to expire (review 55 S3).
    release_state: AtomicU8,
    /// Why the last release was refused.
    refusal: Mutex<Option<&'static str>>,
    /// The release was refused because the volume is not durable: the
    /// repairs pending and the lost-list marker, as the answer states them.
    not_durable: Mutex<Option<NotDurable>>,
    /// The detach's answer, written once by the thread that ran it.
    mailbox: Mutex<Option<DetachBody>>,
    /// The detach delivered its answer. Unlike the mailbox it survives
    /// [`take_outcome`](Self::take_outcome), so a quiesce that comes after the
    /// answer was read never runs the detach a second time (review E S6).
    delivered: AtomicBool,
    ended: Condvar,
    /// `post` ran.
    stopped: AtomicBool,
    /// What `status` reads of the remote half, the evictor and the publisher.
    status: Arc<StatusCell>,
    /// Where `gc --remote-scan` leaves its request for the driver.
    scan_desk: Arc<ScanDesk>,
    /// Where `gc --bucket-compare` leaves its request for the driver.
    compare_desk: Arc<CompareDesk>,
    /// The lost-list marker's path (`state/gc/lost`), given at construction.
    /// A path, not a store handle: a clone of the store would keep the
    /// volume's `LOCK` past the detach.
    marker: std::path::PathBuf,
    /// Asks the remote driver to stop, without joining it (set when the driver
    /// starts); `QuiesceAll` calls it for every volume before any per-volume
    /// work, so a caller waiting on the driver's scan desk of a later volume
    /// is not held behind the earlier volumes' quiesces.
    driver_cancel: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Extra joins a test makes `post` run, to see them bounded.
    #[cfg(test)]
    test_joins: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
    /// Makes the detach helper panic before its final cut, so it never delivers.
    #[cfg(test)]
    test_panic: AtomicBool,
    /// What the tier's stop was given to wait for its collector.
    #[cfg(test)]
    test_tier_bound: Arc<Mutex<Option<Duration>>>,
    /// The stop points a test made panic (each hit once).
    #[cfg(feature = "testsupport")]
    stop_panics: Mutex<Vec<StopPoint>>,
    /// The remote driver was started and has not armed the half yet (C1): set
    /// before its thread starts, cleared at the arm. Until then the collector
    /// has not read what a clean answer would stand on (the index warm-up, the
    /// scan), so a detach releases nothing.
    unarmed: AtomicBool,
}

impl std::fmt::Debug for RemoteShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteShared")
            .field("mode", &*lock(&self.mode))
            .finish_non_exhaustive()
    }
}

impl RemoteShared {
    /// A shared remote half over the pieces the open built.
    #[allow(
        clippy::too_many_arguments,
        reason = "the one constructor of the shared state: each argument is a distinct handle the open built"
    )]
    pub(super) fn new(
        authority: Authority,
        tier: TieredSegments,
        publisher: Publisher,
        settings: DetachSettings,
        cancel: Arc<dyn Fn() -> bool + Send + Sync>,
        clock: Arc<dyn Clock>,
        half: Arc<SwitchHalf>,
        voldir: &std::path::Path,
    ) -> Self {
        Self {
            authority,
            tier: Mutex::new(Some(tier)),
            repair: publisher.repair_sink(),
            publisher: Mutex::new(Some(Arc::new(publisher))),
            half,
            reapers: Arc::default(),
            evictor: Mutex::new(None),
            readahead: Mutex::new(None),
            owns_lease: AtomicBool::new(false),
            settings,
            cancel,
            clock,
            mode: Mutex::new(DetachMode::Quiesce),
            pre: Mutex::new(Pre {
                steps: Vec::new(),
                state: PreState::NotRun,
            }),
            release_state: AtomicU8::new(RUNNING),
            refusal: Mutex::new(None),
            not_durable: Mutex::new(None),
            mailbox: Mutex::new(None),
            delivered: AtomicBool::new(false),
            ended: Condvar::new(),
            stopped: AtomicBool::new(false),
            status: Arc::new(StatusCell::new()),
            scan_desk: Arc::new(ScanDesk::new()),
            compare_desk: Arc::new(CompareDesk::new()),
            marker: voldir.join(lunix_format::paths::local::state_gc_lost()),
            driver_cancel: Mutex::new(None),
            #[cfg(test)]
            test_joins: Mutex::new(Vec::new()),
            #[cfg(test)]
            test_panic: AtomicBool::new(false),
            #[cfg(test)]
            test_tier_bound: Arc::new(Mutex::new(None)),
            #[cfg(feature = "testsupport")]
            stop_panics: Mutex::new(Vec::new()),
            unarmed: AtomicBool::new(false),
        }
    }

    /// The lease.
    pub fn authority(&self) -> &Authority {
        &self.authority
    }

    /// The remote half the collector was built with.
    pub fn half(&self) -> Arc<SwitchHalf> {
        Arc::clone(&self.half)
    }

    /// The tier, until the stop.
    pub fn tier(&self) -> Option<TieredSegments> {
        lock(&self.tier).clone()
    }

    /// What `status` reads.
    pub fn status(&self) -> &Arc<StatusCell> {
        &self.status
    }

    /// The desk of `gc --remote-scan`.
    pub fn scan_desk(&self) -> &Arc<ScanDesk> {
        &self.scan_desk
    }

    /// The desk of `gc --bucket-compare`.
    pub fn compare_desk(&self) -> &Arc<CompareDesk> {
        &self.compare_desk
    }

    /// True while the lost-list marker stands, read from the file itself (the
    /// status figure can be a second old). A marker whose state cannot be read
    /// stands: the answer fails closed.
    pub fn list_lost(&self) -> bool {
        match std::fs::symlink_metadata(&self.marker) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                tracing::warn!(error = %e, "the lost-list marker cannot be read; read as standing");
                true
            }
        }
    }

    /// Registers how to ask the remote driver to stop (once per tenure).
    pub(super) fn set_driver_cancel(&self, f: Box<dyn Fn() + Send + Sync>) {
        *lock(&self.driver_cancel) = Some(f);
    }

    /// Asks the remote driver to stop and returns at once; the driver's stop
    /// step (stage `Driver`) still joins it. A no-op when no driver runs.
    pub fn cancel_driver(&self) {
        if let Some(f) = &*lock(&self.driver_cancel) {
            f();
        }
    }

    /// The settings.
    pub fn settings(&self) -> &DetachSettings {
        &self.settings
    }

    /// The evictor, until the stop.
    pub fn evictor(&self) -> Option<Arc<Evictor>> {
        lock(&self.evictor).clone()
    }

    pub(super) fn set_evictor(&self, ev: Arc<Evictor>) {
        *lock(&self.evictor) = Some(ev);
    }

    pub(super) fn readahead(&self) -> Option<Arc<ReadaheadHandle>> {
        lock(&self.readahead).clone()
    }

    pub(super) fn set_readahead(&self, ra: ReadaheadHandle) {
        *lock(&self.readahead) = Some(Arc::new(ra));
    }

    pub(super) fn set_owns_lease(&self) {
        self.owns_lease.store(true, Ordering::Release);
    }

    /// The remote driver is about to start: until [`Self::note_armed`] a
    /// release is refused (C1). Called before its thread exists, so no detach
    /// can find the half unarmed and the driver not yet noted.
    pub(super) fn note_driver_started(&self) {
        self.unarmed.store(true, Ordering::SeqCst);
    }

    /// The driver armed the half (or never started): a release may go on.
    pub(super) fn note_armed(&self) {
        self.unarmed.store(false, Ordering::SeqCst);
    }

    /// The driver was started and has not armed the half: what C1 refuses a
    /// release on (tests wait for it to end before they detach).
    #[cfg(feature = "testsupport")]
    pub fn driver_unarmed(&self) -> bool {
        self.unarmed.load(Ordering::SeqCst)
    }

    /// Makes `point` panic once, the next time the stop reaches it (tests).
    #[cfg(feature = "testsupport")]
    pub fn inject_stop_panic(&self, point: StopPoint) {
        lock(&self.stop_panics).push(point);
    }

    /// How many injected panics did not fire yet (tests).
    #[cfg(feature = "testsupport")]
    pub fn stop_panics_left(&self) -> usize {
        lock(&self.stop_panics).len()
    }

    /// True once when a test asked `point` to panic.
    fn injected(&self, point: StopPoint) -> bool {
        #[cfg(feature = "testsupport")]
        {
            let mut g = lock(&self.stop_panics);
            if let Some(i) = g.iter().position(|p| *p == point) {
                g.remove(i);
                return true;
            }
        }
        let _ = point;
        false
    }

    /// The publisher's status, `None` while the driver holds it or after the
    /// stop.
    pub fn publish_status(&self) -> Option<PublishStatus> {
        self.publisher().map(|p| p.status())
    }

    /// The publisher's repair port for the collector's half.
    pub(super) fn repair_sink(&self) -> Arc<dyn lunix_gc::remote::ports::RepairSink> {
        Arc::clone(&self.repair)
    }

    /// The publisher's repair port, for a test that asks for repairs itself.
    #[cfg(feature = "testsupport")]
    pub fn repair_port(&self) -> Arc<dyn lunix_gc::remote::ports::RepairSink> {
        self.repair_sink()
    }

    /// The clock the remote half runs on (tests: the base of a repair's due
    /// time).
    #[cfg(feature = "testsupport")]
    pub fn half_clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock)
    }

    /// Tells the publisher where its repairs are audited. False when the
    /// publisher is not in place (the attach driver holds it), which the
    /// caller reports.
    pub(super) fn set_repair_events(
        &self,
        events: Arc<dyn lunix_sync::publish::RepairEvents>,
    ) -> bool {
        match self.publisher() {
            Some(p) => {
                p.set_repair_events(events);
                true
            }
            None => false,
        }
    }

    fn publisher(&self) -> Option<Arc<Publisher>> {
        lock(&self.publisher).clone()
    }

    /// The attach driver takes the publisher for its rounds (`None` when it is
    /// shared, which only a bug causes).
    pub(super) fn take_publisher(&self) -> Option<Publisher> {
        let arc = lock(&self.publisher).take()?;
        Arc::try_unwrap(arc).ok()
    }

    pub(super) fn put_publisher(&self, publisher: Publisher) {
        *lock(&self.publisher) = Some(Arc::new(publisher));
    }

    /// The mode cell.
    pub fn mode(&self) -> DetachMode {
        *lock(&self.mode)
    }

    /// Sets the mode cell. The daemon calls it with [`DetachMode::Detach`]
    /// only after `TRY_STOP_DEV` succeeded.
    pub fn set_mode(&self, mode: DetachMode) {
        *lock(&self.mode) = mode;
    }

    /// Registers a stop that `pre_release` runs (the reaper, the evictor, the
    /// remote driver). Steps run in the order of [`StopStage`], whatever
    /// the order they were registered in (two of one stage keep theirs).
    ///
    /// The registry closes once its steps ran (by `pre_release`, or by
    /// [`post`](Self::post) when the half ends without a release): a step added
    /// after that could never be proven stopped, so it is refused and the half
    /// reads not idle from then on (no release). The caller must then not start
    /// what the step would stop (review 55 S6).
    ///
    /// # Errors
    /// [`RegistryClosed`] when the steps already ran.
    pub fn add_pre_release_step(
        &self,
        stage: StopStage,
        step: PreReleaseStep,
    ) -> std::result::Result<(), RegistryClosed> {
        let mut pre = lock(&self.pre);
        if pre.state != PreState::NotRun {
            pre.state = PreState::NotIdle;
            tracing::warn!(
                step = stage.name(),
                "a stop was registered after the stops ran"
            );
            return Err(RegistryClosed);
        }
        pre.steps.push((stage, step));
        Ok(())
    }

    /// The stages that have a stop registered (tests: what the remote half
    /// registered, in the order of the stops).
    #[cfg(feature = "testsupport")]
    pub fn pre_release_stages(&self) -> Vec<StopStage> {
        let mut v: Vec<StopStage> = lock(&self.pre).steps.iter().map(|(s, _)| *s).collect();
        v.sort();
        v
    }

    /// The reapers of the tenure (tests).
    #[cfg(feature = "testsupport")]
    pub fn reapers(&self) -> Vec<Arc<lunix_sync::reap::Reaper>> {
        lock(&self.reapers).clone()
    }

    pub(super) fn reaper_list(&self) -> Arc<Mutex<Vec<Arc<lunix_sync::reap::Reaper>>>> {
        Arc::clone(&self.reapers)
    }

    /// True when `pre_release` ran and every step proved its part idle.
    pub fn pre_release_idle(&self) -> bool {
        lock(&self.pre).state == PreState::Idle
    }

    /// Stops every user of the bucket that could delete or evict, and proves
    /// it, within `bound` in all (a step that finds the bound used up is
    /// asked to stop at once and counted as not idle when it cannot).
    /// Idempotent: the second call answers what the first found. Returns
    /// whether the half is idle.
    pub fn pre_release(&self, bound: Duration) -> bool {
        let steps = {
            let mut pre = lock(&self.pre);
            if pre.state != PreState::NotRun {
                return pre.state == PreState::Idle;
            }
            // The state leaves `NotRun` with the steps taken, so a step added
            // while these run is refused instead of lost.
            pre.state = PreState::Running;
            std::mem::take(&mut pre.steps)
        };
        self.run_steps(steps, bound)
    }

    /// Runs `steps` within `bound` in all and records the answer.
    fn run_steps(&self, mut steps: Vec<(StopStage, PreReleaseStep)>, bound: Duration) -> bool {
        // Stable: two steps of one stage keep their registration order.
        steps.sort_by_key(|(stage, _)| *stage);
        let started = self.clock.monotonic();
        let mut idle = true;
        for (stage, step) in steps {
            let name = stage.name();
            let left = bound.saturating_sub(self.clock.monotonic().saturating_sub(started));
            // A panicking stop must not skip the stops behind it nor the
            // answer: it proves nothing idle, so it is `NotIdle` (no release),
            // and the others still run.
            let inject = self.injected(StopPoint::Stage(stage));
            let end = catch_unwind(AssertUnwindSafe(|| {
                assert!(!inject, "test: the {name} stop panics");
                step(left)
            }));
            match end {
                Ok(StepEnd::Idle) => {}
                Ok(StepEnd::NotIdle) => {
                    tracing::warn!(step = name, "the remote half did not stop idle: no release");
                    idle = false;
                }
                Err(_) => {
                    tracing::error!(
                        step = name,
                        "a stop panicked: the remote half is not idle, no release"
                    );
                    idle = false;
                }
            }
        }
        if self.clock.monotonic().saturating_sub(started) > bound {
            tracing::warn!("the remote half's stop passed its bound: no release");
            idle = false;
        }
        // Only `Running` becomes the answer: a step added while these ran was
        // refused and left `NotIdle`, which stays (review runF S3).
        let mut pre = lock(&self.pre);
        if pre.state == PreState::Running {
            pre.state = if idle {
                PreState::Idle
            } else {
                PreState::NotIdle
            };
        }
        pre.state == PreState::Idle
    }

    /// A watchdog gives the quiesce up: the helper thread may still run and
    /// may still publish, but it never releases. When the helper had already
    /// started the release the answer is [`Abandon::ReleaseInFlight`] and
    /// nothing was given up.
    pub fn abandon(&self) -> Abandon {
        match self.release_state.compare_exchange(
            RUNNING,
            ABANDONED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) | Err(ABANDONED) => Abandon::Abandoned,
            Err(_) => Abandon::ReleaseInFlight,
        }
    }

    /// The cap on a release: a read and a write, each bounded by the lease
    /// backend's call cap, which the attach validates to at most
    /// [`LEASE_CALL_CAP_MAX`].
    pub fn release_cap(&self) -> Duration {
        LEASE_CALL_CAP_MAX.saturating_mul(2)
    }

    /// Waits up to `timeout` for the helper's answer without taking it.
    pub fn wait_finished(&self, timeout: Duration) -> bool {
        let g = lock(&self.mailbox);
        let (g, _) = self
            .ended
            .wait_timeout_while(g, timeout, |m| m.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.is_some()
    }

    /// Records a refusal that the answer must state as `NotDurable`.
    fn refuse_not_durable(&self, nd: NotDurable) -> Error {
        *lock(&self.not_durable) = Some(nd);
        tracing::warn!(
            repairs_pending = nd.repairs_pending,
            list_lost = nd.list_lost,
            "detach: not durable, the lease is not released"
        );
        Error::Refused {
            why: "not durable: not released",
        }
    }

    fn refuse(&self, why: &'static str) -> Error {
        *lock(&self.refusal) = Some(why);
        tracing::warn!(why, "detach: the lease is not released");
        Error::Refused { why }
    }

    /// Stops the publisher, the renewer (once owned) and the tier; never
    /// releases the lease. Idempotent. After a detach the engine has stopped
    /// cutting (the write latch), after a quiesce the process exits.
    pub fn post(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        // A half that ends without a quiesce (a failed attach, a dropped
        // stack) never ran its stops: they run now, stop only, before the
        // publisher goes (review 55 S6). The answer is recorded but nothing
        // releases after `post`.
        let unrun = {
            let mut pre = lock(&self.pre);
            if pre.state == PreState::NotRun {
                pre.state = PreState::Running;
                Some(std::mem::take(&mut pre.steps))
            } else {
                None
            }
        };
        if let Some(steps) = unrun {
            self.run_steps(steps, self.settings.stop_bound);
        }
        // The stops ran: neither holds a tier clone any more. A drop that
        // panics is logged and skipped: the parts behind it still stop.
        guarded("evictor drop", || drop(lock(&self.evictor).take()));
        guarded("readahead drop", || drop(lock(&self.readahead).take()));
        // A swap the collector was making at the stop leaves its old half in
        // the retired list after the stop took the rest: nobody else takes it.
        let late = self.half.take_retired();
        bounded_join("late-half", self.settings.stop_join, move || drop(late));
        // Each join is bounded and a join that passes its bound is skipped
        // (logged once): the process or the slot ends anyway. They run one
        // after the other, so `post` takes at most `JOINS * stop_join`. A join
        // whose helper panicked is over at once (its handles dropped while it
        // unwound) and also logged.
        let bound = self.settings.stop_join;
        // Taken into a local first: the last handle's drop joins the
        // publisher's threads, which must not happen under the mutex.
        let publisher = lock(&self.publisher).take();
        let panic_publisher = self.injected(StopPoint::Publisher);
        bounded_join("publisher", bound, move || {
            assert!(!panic_publisher, "test: the publisher's stop panics");
            drop(publisher);
        });
        if self.owns_lease.load(Ordering::Acquire) {
            let authority = self.authority.clone();
            bounded_join("renewer", bound, move || authority.stop_renewer());
        }
        let tier = lock(&self.tier).take();
        let panic_tier = self.injected(StopPoint::Tier);
        #[cfg(test)]
        let seen = Arc::clone(&self.test_tier_bound);
        bounded_join("tier", bound, move || {
            assert!(!panic_tier, "test: the tier's stop panics");
            if let Some(tier) = tier {
                // The collector gets a share of the join; the checkpoint after
                // it needs the rest (a stop that ends at the bound would leave
                // it none).
                let within = tier_stop_share(bound);
                #[cfg(test)]
                {
                    *lock(&seen) = Some(within);
                }
                if let Err(e) = tier.shutdown_within(within) {
                    tracing::warn!(error = %e, "the tier did not checkpoint at stop");
                }
            }
        });
        #[cfg(test)]
        for join in std::mem::take(&mut *lock(&self.test_joins)) {
            bounded_join("test", bound, join);
        }
    }

    fn deliver(&self, body: DetachBody) {
        *lock(&self.mailbox) = Some(body);
        self.delivered.store(true, Ordering::SeqCst);
        self.ended.notify_all();
    }

    /// The detach's answer without taking it (`None` until it was written).
    pub fn peek_outcome(&self) -> Option<DetachBody> {
        lock(&self.mailbox).clone()
    }

    /// The detach's answer, once the thread that ran it has written it.
    pub fn take_outcome(&self) -> Option<DetachBody> {
        lock(&self.mailbox).take()
    }

    /// True once the detach's thread wrote its answer (it has ended).
    pub fn detach_finished(&self) -> bool {
        lock(&self.mailbox).is_some()
    }

    /// Waits up to `timeout` for the detach's answer.
    pub fn wait_outcome(&self, timeout: Duration) -> Option<DetachBody> {
        let mut g = lock(&self.mailbox);
        if g.is_none() {
            g = self
                .ended
                .wait_timeout(g, timeout)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        g.take()
    }

    /// The engine's `quiesce()` for a backend volume: `pre_release` in both
    /// modes, then the mode's own steps, then `post`. See the module
    /// documentation.
    ///
    /// # Errors
    /// The engine's final commit failing (`Quiesce`), or the final cut
    /// failing (`Detach`: the answer is still delivered).
    pub fn run_quiesce(&self, engine: &Engine) -> Result<()> {
        if self.delivered.load(Ordering::SeqCst) {
            // The detach already ran to its answer (the helper of an earlier
            // call that a watchdog gave up, or a retry after the answer was
            // read): it is never run twice, which would overwrite the answer
            // and could release a second time.
            return Ok(());
        }
        let mode = self.mode();
        let began = self.clock.monotonic();
        // In Detach mode the guard stands before the stops run: a panic in a
        // stop must still answer, or the slot stays `Detaching`. It acts only
        // while no answer was delivered, so every return path that delivered
        // (the normal one) leaves it silent.
        let _unwind = matches!(mode, DetachMode::Detach { .. }).then(|| AnswerOnUnwind(self));
        self.pre_release(pre_release_bound(mode, &self.settings));
        match mode {
            DetachMode::Quiesce => {
                // A failed (or panicking) final commit still stops the
                // renewer, the publisher and the tier: nothing keeps running
                // after the half was stopped.
                let result = self.guarded_engine(|| engine.quiesce());
                if result.is_ok() {
                    self.quiesce_drain(engine, self.clock.monotonic().saturating_sub(began));
                }
                self.post();
                result
            }
            DetachMode::Detach {
                publish_bound,
                release,
            } => {
                #[cfg(test)]
                assert!(
                    !self.test_panic.load(Ordering::SeqCst),
                    "test: the detach helper panics"
                );
                let link = PubLink {
                    sh: self,
                    release: release && publish_bound.is_some(),
                };
                let result = self
                    .guarded_engine(|| engine.detach_async(&link, DetachOptions { publish_bound }));
                // Copied out: the guard is a leaf and must not be held across
                // the engine's status (a call into other locks).
                let refusal = *lock(&self.refusal);
                let not_durable = *lock(&self.not_durable);
                let (body, failed) = match result {
                    Ok(o) => (
                        // The release ran after a drain that succeeded, so a
                        // recorded not-durable refusal is the reason the lease
                        // was left to expire.
                        match (
                            not_durable,
                            body_of(o, release, refusal, engine.async_status().authority_tip),
                        ) {
                            (Some(nd), DetachBody::LeftToExpire { .. }) => DetachBody::NotDurable {
                                repairs_pending: nd.repairs_pending,
                                list_lost: nd.list_lost,
                            },
                            // The marker stands though no release was refused for
                            // it (`--no-wait` releases nothing, and so checks
                            // nothing): the answer still says the local copy may
                            // be the last one of an object the bucket lacks.
                            (
                                None,
                                DetachBody::LeftToExpire {
                                    reason,
                                    unpublished_bytes,
                                },
                            ) if self.list_lost() => DetachBody::LeftToExpire {
                                reason: format!(
                                    "{reason}; the condemned list was lost: keep the local copy"
                                ),
                                unpublished_bytes,
                            },
                            (_, body) => body,
                        },
                        None,
                    ),
                    Err(e) => {
                        tracing::warn!(error = %e, "detach: the final cut failed; the lease is left to expire");
                        (
                            DetachBody::LeftToExpire {
                                reason: format!("the final cut failed: {e}"),
                                unpublished_bytes: u64::MAX,
                            },
                            Some(e),
                        )
                    }
                };
                self.post();
                self.deliver(body);
                failed.map_or(Ok(()), Err)
            }
        }
    }

    /// The engine's final cut, with a panic in it turned into an error: the
    /// stops behind it (publisher, renewer, tier) and the answer must still
    /// run.
    fn guarded_engine<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let inject = self.injected(StopPoint::Engine);
        match catch_unwind(AssertUnwindSafe(|| {
            assert!(!inject, "test: the engine's final cut panics");
            f()
        })) {
            Ok(r) => r,
            Err(_) => {
                tracing::error!("the engine's final cut panicked; the lease is left to expire");
                Err(Error::Refused {
                    why: "the engine's final cut panicked",
                })
            }
        }
    }

    /// The best-effort publish drain of a quiesce: what is cut locally is
    /// safe either way, so a failure only logs.
    fn quiesce_drain(&self, engine: &Engine, elapsed: Duration) {
        let bound = quiesce_drain_bound(&self.settings, elapsed);
        if bound.is_zero() {
            return;
        }
        let Some(p) = self.publisher() else {
            return;
        };
        let target = engine.tip().0;
        let never = || false;
        let ctl = DrainCtl {
            slice: Some(self.settings.poll),
            cancel: &never,
        };
        match drain_sliced(&p, target, bound, &ctl) {
            Ok(SlicedDrain::Done) => {}
            Ok(SlicedDrain::TimedOut { tip }) => {
                tracing::warn!(
                    tip = tip.0,
                    target = target.0,
                    "quiesce: the final commit is not published; the next attach publishes it"
                );
            }
            Ok(SlicedDrain::Cancelled) => {}
            Err(e) => {
                tracing::warn!(error = %e, "quiesce: publication stopped; the next attach publishes the rest");
            }
        }
    }
}

/// What the engine's outcome says to the operator. A figure that is not known
/// (nothing was cut) is `u64::MAX`, never 0: zero would claim that nothing is
/// at risk.
#[must_use]
pub fn body_of(
    o: DetachOutcome,
    release_asked: bool,
    refusal: Option<&str>,
    authority_tip: Option<lunix_format::CommitSeq>,
) -> DetachBody {
    match o {
        DetachOutcome::Released { final_seq } => DetachBody::Released {
            final_seq: final_seq.0,
        },
        DetachOutcome::LeftToExpire {
            final_seq,
            unpublished_bytes,
            why,
        } => DetachBody::LeftToExpire {
            reason: reason(why, release_asked, refusal),
            // A final FULL the authority does not have is not "0 bytes at
            // risk" whatever the pressure view says: its size is not known.
            unpublished_bytes: if unpublished_bytes == 0
                && authority_tip.is_none_or(|t| t < final_seq)
            {
                u64::MAX
            } else {
                unpublished_bytes
            },
        },
        DetachOutcome::Fenced { .. } => DetachBody::Fenced,
        DetachOutcome::Claiming => DetachBody::LeftToExpire {
            reason: "the attach was not confirmed: nothing was cut or published".to_owned(),
            unpublished_bytes: u64::MAX,
        },
        DetachOutcome::Held => DetachBody::LeftToExpire {
            reason: "a control hold keeps cuts out: nothing was cut or published".to_owned(),
            unpublished_bytes: u64::MAX,
        },
    }
}

fn reason(why: ExpireReason, release_asked: bool, refusal: Option<&str>) -> String {
    match why {
        ExpireReason::NoWait => "--no-wait: the final commit was not published".to_owned(),
        ExpireReason::TimedOut => {
            "the final commit did not reach the bucket within the publish bound".to_owned()
        }
        ExpireReason::DrainFailed => {
            "publication stopped before the final commit reached the bucket".to_owned()
        }
        ExpireReason::ReleaseFailed => refusal.map_or_else(
            || {
                if release_asked {
                    "the lease release was not confirmed".to_owned()
                } else {
                    "release not requested".to_owned()
                }
            },
            str::to_owned,
        ),
        ExpireReason::JournalNotCovered => "the final cut did not cover the journal".to_owned(),
        ExpireReason::TipMoved => "the chain moved after the final cut".to_owned(),
    }
}

/// Why a detach is not durable (the `NotDurable` answer's two figures).
#[derive(Clone, Copy, Debug)]
struct NotDurable {
    repairs_pending: u64,
    list_lost: bool,
}

/// The publisher and the lease as the engine's detach needs them.
struct PubLink<'a> {
    sh: &'a RemoteShared,
    /// The operator asked for a release (and for a publish).
    release: bool,
}

impl DetachLink for PubLink<'_> {
    fn drain(&self, target: lunix_format::CommitSeq, bound: Duration) -> Result<Drained> {
        let Some(p) = self.sh.publisher() else {
            return Err(Error::Closed);
        };
        let cancel = || (self.sh.cancel)();
        let ctl = DrainCtl {
            slice: Some(self.sh.settings.poll),
            cancel: &cancel,
        };
        match drain_sliced(&p, target, bound, &ctl) {
            Ok(SlicedDrain::Done) => Ok(Drained::Done),
            Ok(SlicedDrain::TimedOut { .. }) => Ok(Drained::TimedOut),
            Ok(SlicedDrain::Cancelled) => Err(Error::Refused {
                why: "the daemon is shutting down",
            }),
            Err(e) => {
                tracing::warn!(error = %e, "detach: the publisher stopped");
                Err(Error::Closed)
            }
        }
    }

    fn release(&self) -> Result<()> {
        // Every guard answers `Err`, which the engine reports as
        // `ReleaseFailed`: the lease expires on its own.
        if !self.release {
            return Err(self.sh.refuse("release not requested"));
        }
        if !self.sh.pre_release_idle() {
            return Err(self.sh.refuse(
                "the remote half did not stop idle (reaper, evictor or driver): not released",
            ));
        }
        // Not durable (M6): a referenced object whose bucket copy may be gone
        // has its repair pending, or the condemned list of an earlier life
        // was lost. The lease is left to expire: a clean answer here would
        // tell the operator the bucket holds everything, and "destroy the
        // local copy and import" would lose the last copy of the object.
        let stats = lunix_gc::remote::ports::RemoteHalf::stats(&*self.sh.half);
        let list_lost = self.sh.list_lost();
        if stats.repairs_pending > 0 || list_lost {
            return Err(self.sh.refuse_not_durable(NotDurable {
                repairs_pending: stats.repairs_pending,
                list_lost,
            }));
        }
        // The driver had not armed the half (C1): the collector never read
        // what a clean answer would stand on (the index warm-up, the scan).
        // After the M6 check, so a standing marker or a pending repair still
        // answers `NotDurable`. No release; the lease is left to expire.
        if self.sh.unarmed.load(Ordering::SeqCst) {
            return Err(self.sh.refuse(
                "the remote half was not armed yet (the index warm-up had not ended): not released",
            ));
        }
        // The last check, and the one that counts: from here a watchdog finds
        // the release in flight and waits for it.
        if self
            .sh
            .release_state
            .compare_exchange(RUNNING, RELEASING, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(self
                .sh
                .refuse("the quiesce passed its watchdog: the helper never releases"));
        }
        match self.sh.authority.release() {
            Released::Confirmed => Ok(()),
            Released::NotConfirmed => Err(self.sh.refuse("the lease release was not confirmed")),
        }
    }
}

/// The engine of a backend volume as the ublk layer sees it: every call goes
/// to the engine except `quiesce`, which runs the remote half's stop around
/// the engine's own final cut ([`RemoteShared::run_quiesce`]).
pub struct RemoteEngine {
    engine: Arc<Engine>,
    shared: Arc<RemoteShared>,
}

impl RemoteEngine {
    /// The decorator over `engine`.
    #[must_use]
    pub fn new(engine: Arc<Engine>, shared: Arc<RemoteShared>) -> Self {
        Self { engine, shared }
    }
}

impl std::fmt::Debug for RemoteEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteEngine").finish_non_exhaustive()
    }
}

impl BlockEngine for RemoteEngine {
    fn size_bytes(&self) -> u64 {
        self.engine.size_bytes()
    }

    fn queue_handler(&self, cfg: &QueueConfig) -> Result<Box<dyn QueueHandler>> {
        let inner = self.engine.queue_handler(cfg)?;
        // The readahead observes every guest read once (carry 42).
        Ok(match self.shared.readahead() {
            Some(ra) => Box::new(Observing { inner, ra }),
            None => inner,
        })
    }

    fn grow(&self, new_size_bytes: u64) -> Result<()> {
        self.engine.grow(new_size_bytes)
    }

    fn set_on_resize(&self, hook: Arc<dyn ResizeHook>) {
        self.engine.set_on_resize(hook);
    }

    fn quiesce(&self) -> Result<()> {
        self.shared.run_quiesce(&self.engine)
    }

    fn stats(&self) -> EngineStats {
        self.engine.stats()
    }
}

/// A queue handler that tells the readahead which chunks a guest read touches:
/// one observation per read, however long (`observe_range` is one `try_send`,
/// so it is safe on the queue thread).
struct Observing {
    inner: Box<dyn QueueHandler>,
    ra: Arc<ReadaheadHandle>,
}

impl QueueHandler for Observing {
    fn on_request(&mut self, req: IoRequest, buf: &mut [u8], done: &mut dyn Completer) {
        if req.op == IoOp::Read && req.len > 0 {
            let chunk = u64::from(self.ra.chunk_size);
            let first = req.offset_bytes / chunk;
            let last = req.offset_bytes.saturating_add(u64::from(req.len) - 1) / chunk;
            // A read spans at most `i32::MAX / chunk_size` chunks; a count that
            // does not fit is dropped like a full queue.
            if let Ok(count) = u32::try_from(last.saturating_sub(first).saturating_add(1)) {
                self.ra.ra.observe_range(first, count);
            }
        }
        self.inner.on_request(req, buf, done);
    }

    fn poll(&mut self, done: &mut dyn Completer) {
        self.inner.poll(done);
    }

    fn wake_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.inner.wake_fd()
    }
}

/// The stall watchdog of a detach (design 3.5, S5). A write parked at `B_max`
/// has no deadline and a write parked for the fence ends only when the fence
/// resolves, so a queue drain behind them would never finish. After
/// `TRY_STOP_DEV` succeeded the watchdog probes every `probe` until it is
/// stopped (the detach returned): when the writes are stalled or the lease is
/// not `Live` it calls `close`, which fails the parked writes (ENOSPC for the
/// space gate's waiters, EIO for the engine's). Only unacknowledged writes
/// fail, and the latch is one-way: the detach is already committed.
pub struct StallWatchdog {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl StallWatchdog {
    /// Starts probing every `probe`.
    ///
    /// # Errors
    /// The thread could not be spawned.
    pub fn start(
        probe: Duration,
        stalled: impl Fn() -> bool + Send + 'static,
        close: impl Fn() + Send + 'static,
    ) -> std::io::Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let s = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("lunixd-stall".into())
            .spawn(move || {
                let (flag, cv) = &*s;
                let mut closed = false;
                loop {
                    let g = lock(flag);
                    let (g, _) = cv
                        .wait_timeout_while(g, probe, |done| !*done)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if *g {
                        return;
                    }
                    drop(g);
                    if !closed && stalled() {
                        tracing::warn!("detach: writes are stalled or the lease is not live; failing the parked writes");
                        close();
                        closed = true;
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// The watchdog of a detach of `stack`: stalled when the unsynced bytes
    /// are at `B_max` or the lease is not `Live`; closing fails the space
    /// gate's waiters (ENOSPC) and the engine's parked writes (EIO).
    ///
    /// # Errors
    /// The thread could not be spawned.
    pub fn for_stack(stack: &VolumeStack, shared: &RemoteShared) -> std::io::Result<Self> {
        let probed = Arc::clone(&stack.engine);
        let closed = Arc::clone(&stack.engine);
        let space = Arc::clone(&stack.space);
        let authority = shared.authority().clone();
        Self::start(
            shared.settings().drain_probe,
            move || {
                probed.async_status().level == PressureLevel::Stalled
                    || AuthorityState::fence(&authority) != FenceState::Live
            },
            move || {
                space.begin_close();
                closed.begin_close(Duration::ZERO);
            },
        )
    }

    /// Stops the probe and joins its thread.
    pub fn stop(mut self) {
        self.end();
    }

    fn end(&mut self) {
        let (flag, cv) = &*self.stop;
        *lock(flag) = true;
        cv.notify_all();
        if let Some(t) = self.thread.take() {
            if t.join().is_err() {
                tracing::error!("the stall watchdog panicked");
            }
        }
    }
}

impl Drop for StallWatchdog {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "detach_tests.rs"]
mod tests;
