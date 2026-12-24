//! The remote GC wiring of an attached backend volume (M16 run H, design 3.3,
//! 3.2 and 4).
//!
//! The collector is built at open with an unarmed [`SwitchHalf`] (it never
//! vouches, admits or deletes). After the attach returned, this module starts
//! the **remote driver** thread `lunixd-remote-<name>`, which brings one
//! tenure up in the by-hand order of the hard gate, each step taking the
//! witness of the one before it, so the order cannot be swapped:
//!
//! 1. [`PassFloor`]: `passfloor::seed` (RC18);
//! 2. [`WarmDone`]: the warmer to its end with the index `Complete` (a volume
//!    whose index is whole needs none);
//! 3. [`Inventory`]: the tier's inventory of the bucket, once per tenure (O8);
//! 4. [`Scanned`]: the scan of the bucket;
//! 5. [`Roots`]: `PublishRoots`, the commit reads and their warm-up (4.4);
//! 6. the reaper, the `LeaseView` and `build_half`, over the confirmed claim;
//! 7. `SwitchHalf::arm`, which stores the set: the collector's first `adopt_ports`
//!    call adopts it and samples the half's `confirmed_at` there.
//!
//! Until step 7 every admit is `Later`. The driver then polls the closed state
//! of the half's workers once a second, scans again when the stamp says it is
//! due, and rebuilds the half (the same steps 5 and 6, then
//! [`SwitchHalf::offer`]; the collector's next `adopt_ports` call swaps) when a worker
//! died. It holds no daemon lock across a bucket call.
//!
//! The stops register in the call that starts what they stop
//! ([`RemoteShared::add_pre_release_step`]): the driver (stage `Driver`), the
//! warmer (`Warmer`) and the reaper (`Reaper`). After the reaper's stop ran
//! idle nothing in the process can send a bucket DELETE.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunix_cache::tier::{TieredPacks, TieredSegments};
use lunix_format::VolumeUuid;
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::commit_store::{BucketCommits, RemoteCommits, ScannedCommits};
use lunix_gc::remote::config::{
    ConfigError, RemoteConfig, RemoteGetRate, DEFAULT_REMOTE_GRACE, DEFAULT_REMOTE_SCAN,
};
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::packs::{RemotePacks, ScannedPacks};
use lunix_gc::remote::ports::{Gen, RemoteHalf, RepairAnswer};
use lunix_iface::clock::Clock;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::ctl::BucketCompare;
use lunix_iface::gc::{DeleteFence, DeleteReport, RemoteDeleter, RemoteKey, RemoteObjects};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::store::{
    CommitStore, CondemnedState, GcStateStore, PackRead, PackStore, PinSource, SegmentStore,
    VolumeDir,
};
use lunix_iface::sync::AuthorityState;
use lunix_iface::Error;
use lunix_s3::Backend;
use lunix_sync::chain::{Claimed, RemoteCommitStore};
use lunix_sync::import::{NoWarmPoints, WarmDeps, WarmPhase, Warmer};
use lunix_sync::lease::Authority;
use lunix_sync::reap::evidence;
use lunix_sync::reap::half::{
    build_half, CachedCommits, HalfWiring, HeadWorker, KindWorker, LeaseView, RealTier,
    ReaperSender, SourceWorker, TierLocal, TierPrep,
};
use lunix_sync::reap::kinds::BucketKinds;
use lunix_sync::reap::scan::{BucketReader, ObjectInventory, ScanStamp, Scanner};
use lunix_sync::reap::switch::{GcPorts, MarkProbe, RemoteSet, SwitchHalf};
use lunix_sync::reap::window::PublishRoots;
use lunix_sync::reap::{NoPoints, Reaper};

use super::detach::{bounded_join, RemoteShared, StepEnd, StopStage};
use super::status::{summarise, CompareDesk, DeskGuard, EventSink, ScanDesk, StatusCell, Workers};
use super::{invalid, StackError, VolumeStack};
use crate::lock;

/// The settings of the remote half of GC. One value serves the tier and the
/// half: the tier's grace for a delete mark and the half's `gc_remote_grace`
/// are this one number (review 55: one configured grace).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteGcSettings {
    /// `gc_remote_grace`: every object that may be in the bucket waits
    /// `max(gc_grace, this)`.
    pub grace: Duration,
    /// `gc_remote_scan`: the longest age of the last full bucket scan.
    pub scan: Duration,
    /// `gc_remote_get_rate`.
    pub get_rate: RemoteGetRate,
}

impl Default for RemoteGcSettings {
    fn default() -> Self {
        Self {
            grace: DEFAULT_REMOTE_GRACE,
            scan: DEFAULT_REMOTE_SCAN,
            get_rate: RemoteGetRate::SameAsGc,
        }
    }
}

impl RemoteGcSettings {
    /// The half's own settings.
    ///
    /// # Errors
    /// A zero grace or scan interval.
    pub fn config(&self) -> Result<RemoteConfig, ConfigError> {
        RemoteConfig::new(self.grace, self.scan, self.get_rate)
    }
}

/// Test seams of the driver; empty outside `testsupport`.
#[derive(Clone, Default)]
pub struct HalfHooks {
    /// The half's token counts as confirmed this much later than the attach's
    /// confirm (the "never admits" control; only ever later, the safe way).
    #[cfg(feature = "testsupport")]
    pub confirm_delay: Duration,
    /// No driver starts: the half stays unarmed (a test that builds its own).
    #[cfg(feature = "testsupport")]
    pub disabled: bool,
    /// Set by a test: the next poll finds a worker gone and rebuilds the
    /// half (cleared as it is read).
    #[cfg(feature = "testsupport")]
    pub rebuild: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Set by a test: while set, a rebuild fails at its start (the closed half
    /// stays closed; two failures turn compaction off until the next attach).
    #[cfg(feature = "testsupport")]
    pub rebuild_fails: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Set by a test: a renewer already runs when the attach starts its own, so
    /// that start fails (`Busy`) right after `lease_acquired`.
    #[cfg(feature = "testsupport")]
    pub renewer_taken: bool,
    /// Called at every step of the tenure with its name and whether the half
    /// was armed at that moment.
    #[cfg(feature = "testsupport")]
    #[allow(clippy::type_complexity, reason = "a test callback")]
    pub trace: Option<Arc<dyn Fn(&'static str, bool) + Send + Sync>>,
    /// Called at the crash points of the clearing pass (`gc.lost.before_clear`,
    /// `gc.lost.after_clear`); `true` stops the driver there, as a kill would.
    #[cfg(feature = "testsupport")]
    #[allow(clippy::type_complexity, reason = "a test callback")]
    pub lost_stop: Option<Arc<dyn Fn(&'static str) -> bool + Send + Sync>>,
    /// Wraps the half the driver builds (a test parks an admit inside it).
    #[cfg(feature = "testsupport")]
    #[allow(clippy::type_complexity, reason = "a test callback")]
    pub wrap: Option<Arc<dyn Fn(Arc<dyn RemoteHalf>) -> Arc<dyn RemoteHalf> + Send + Sync>>,
}

impl std::fmt::Debug for HalfHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HalfHooks").finish_non_exhaustive()
    }
}

// ----------------------------------------------------------------- cancel

/// The driver's stop flag: a real-time sleep that a stop ends at once.
#[derive(Default)]
struct Cancel {
    stopped: Mutex<bool>,
    cv: Condvar,
}

impl Cancel {
    fn stop(&self) {
        *lock(&self.stopped) = true;
        self.cv.notify_all();
    }

    fn is_stopped(&self) -> bool {
        *lock(&self.stopped)
    }

    /// Sleeps up to `d`; true when stopped.
    fn sleep(&self, d: Duration) -> bool {
        let g = lock(&self.stopped);
        let (g, _) = self
            .cv
            .wait_timeout_while(g, d, |s| !*s)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *g
    }
}

/// Why a step did not finish.
#[derive(Debug)]
enum Stop {
    /// The driver was stopped.
    Cancelled,
    /// The step failed; the tenure is tried again after a pause.
    Failed(&'static str, Error),
}

fn failed(step: &'static str) -> impl FnOnce(Error) -> Stop {
    move |e| Stop::Failed(step, e)
}

// --------------------------------------------------------------- witnesses

/// `passfloor::seed` ran.
struct PassFloor(());
/// The warmer ended `Done` and the index is `Complete` (or already was).
struct WarmDone(());
/// The tier's inventory of the bucket is rebuilt.
struct Inventory(());
/// The scan of the bucket finished.
struct Scanned(());
/// The roots read, and every commit the window and the listing name is warm.
#[derive(Clone)]
struct Roots {
    roots: Arc<PublishRoots>,
    cached: Arc<CachedCommits>,
}

/// What a tenure keeps across its retries: a step that finished is never run
/// again (review m16h S3), so a failing later step does not repeat the
/// inventory's LIST, the scan or the warm-up.
#[derive(Default)]
struct Progress {
    floor: Option<PassFloor>,
    warmed: Option<WarmDone>,
    inv: Option<Inventory>,
    scanned: Option<(Scanned, Arc<Scanner>)>,
}

impl Progress {
    /// How many steps have a witness.
    fn witnesses(&self) -> usize {
        usize::from(self.floor.is_some())
            + usize::from(self.warmed.is_some())
            + usize::from(self.inv.is_some())
            + usize::from(self.scanned.is_some())
    }
}

/// The failures in a row that set the next pause: a try that gained a witness
/// got further than the last one, so its failure starts the pause over (a step
/// that failed for an hour must not leave the next one waiting five minutes).
fn tries_after(tries: u32, gained: bool) -> u32 {
    if gained {
        0
    } else {
        tries
    }
}

/// What the tenure keeps for the poll loop.
struct Live {
    scanner: Arc<Scanner>,
    /// The roots and the commit memo of the half standing now.
    roots: Roots,
}

/// The longest pause between two tries of a failing step (review m16h S3).
const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// How long a wait on a bucket step goes before it looks at the stop flag.
const SLICE: Duration = Duration::from_millis(50);

/// The pause after `failures` failures in a row: `base` doubled each time,
/// never above [`MAX_BACKOFF`].
pub(super) fn backoff(base: Duration, failures: u32) -> Duration {
    let doubled = base.saturating_mul(1u32.checked_shl(failures.min(16)).unwrap_or(u32::MAX));
    doubled.min(MAX_BACKOFF)
}

/// Everything the driver needs, as owned handles: the driver outlives the
/// call that started it.
struct Ctx {
    uuid: VolumeUuid,
    name: String,
    data: Backend,
    raw: Backend,
    auth: Authority,
    claimed: Arc<Claimed>,
    store: lunix_store::LocalVolume,
    index: Arc<lunix_index::LsmIndex>,
    space: Arc<lunix_space::LunixSpace>,
    codec: Arc<dyn CommitCodec>,
    tier: TieredSegments,
    segments: Arc<super::SwitchSegments>,
    pack_store: Arc<super::SwitchPackStore>,
    pins: Arc<dyn PinSource>,
    clock: Arc<dyn Clock>,
    half: Arc<SwitchHalf>,
    /// For the drain at the stop only; weak, so the driver never keeps the
    /// engine (and the volume's LOCK) alive.
    engine: std::sync::Weak<lunix_engine::Engine>,
    shared: Arc<RemoteShared>,
    settings: RemoteGcSettings,
    open_floor: OpenFloor,
    confirmed_at: Duration,
    poll: Duration,
    hooks: HalfHooks,
    voldir: std::path::PathBuf,
    /// The publisher's repair port: a referenced object whose DELETE may have
    /// landed is put back from its local copy through it.
    repair: Option<Arc<dyn lunix_gc::remote::ports::RepairSink>>,
    /// The remote grace floor of this attach (the one shared function of
    /// `config`): the least wait before a repair sends anything.
    repair_floor: Duration,
    /// The grace a run or pack of a given size asks for, over the client of
    /// this attach (`config::gc_remote_upload_floor`).
    upload_floor: Arc<dyn Fn(u64) -> Duration + Send + Sync>,
    reapers: Arc<Mutex<Vec<Arc<Reaper>>>>,
    /// The reaper's stop is registered (once per tenure, before the first
    /// reaper starts).
    reaper_stop: std::sync::atomic::AtomicBool,
    /// What the compare asked of the publisher, by object: the generation of
    /// the last ask (to withdraw an ask that is no longer missing) and how
    /// often a `Done` of that object was contradicted by the pass's own HEAD
    /// (the object's next generation counts down from `COMPARE_GEN` by it).
    compare_asked: Mutex<std::collections::BTreeMap<ObjectRef, Ask>>,
    /// The warmer's stop is registered (once per tenure).
    warmer_stop: std::sync::atomic::AtomicBool,
    warmer: Arc<Mutex<Option<Warmer>>>,
    cancel: Arc<Cancel>,
    /// What `status` reads, refreshed here (design 3.5 "Locks").
    status: Arc<StatusCell>,
    /// Where `gc --remote-scan` leaves its request.
    desk: Arc<ScanDesk>,
    /// Where `gc --bucket-compare` leaves its request.
    compare_desk: Arc<CompareDesk>,
    /// The audit event lines.
    events: Arc<dyn EventSink>,
    /// The last refresh of the status cell (real time).
    refreshed: Mutex<Option<Instant>>,
    /// The (real) instant of the last scan whose stamp file could not be
    /// written; `None` when the stamp stands.
    unstamped: Mutex<Option<Instant>>,
    /// Step helpers a stop abandoned (they hold the tier and the store, so
    /// `LOCK`): the driver's stop joins them, bounded. Not in the `Ctx` by
    /// `Arc` cycle: the stop step holds this list, not the `Ctx`.
    strays: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

/// How often the driver refreshes the status cell.
const REFRESH: Duration = Duration::from_secs(1);

impl Ctx {
    /// Refreshes the counters of the status cell if the last refresh is a
    /// second old: called from the stop checks of every wait, so a tenure that
    /// warms for minutes still shows its publisher and its counters.
    fn tick(&self) {
        {
            let mut at = lock(&self.refreshed);
            if at.is_some_and(|t| t.elapsed() < REFRESH) {
                return;
            }
            *at = Some(Instant::now());
        }
        self.refresh();
    }

    /// Refreshes what only the driver may read from the tier: its figures (a
    /// tier call can wait for a lock, so never the status call). Called by the
    /// poll loop, once a second, after it armed.
    fn refresh_tier(&self) {
        self.status.set_tier(&self.tier.status());
    }

    /// The index's mode and the warm-up's, published from the first tick on
    /// (not only after the half armed: a lazy index warms for a long time and
    /// a half that never arms must not read as a whole index).
    fn refresh_warm(&self) {
        let w = lock(&self.warmer).as_ref().map(Warmer::status);
        self.status
            .set_warm(self.index.mode() != IndexMode::Complete, w.as_ref());
    }

    /// Refreshes the counters now (the poll loop, once a second).
    fn refresh(&self) {
        self.refresh_warm();
        // The commit track is otherwise pruned by `status` calls only.
        if let Some(track) = self.status.rpo() {
            track.prune(AuthorityState::authority_tip(&self.auth));
        }
        // A scan whose stamp could not be written is kept in memory: it is the
        // newest scan, and the figure must not read "no scan yet" after it.
        let unstamped = lock(&self.unstamped)
            .map(|t| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX));
        let age = match (unstamped, ScanStamp::new(&self.voldir).load()) {
            (Some(ms), _) => Some(ms),
            (None, Ok(Some(at))) => Some(self.clock.now().0.saturating_sub(at.0)),
            (None, Ok(None) | Err(_)) => None,
        };
        if let Some(ev) = self.shared.evictor() {
            self.status.set_unproven(ev.evidence_stats().unproven);
        }
        self.status.set_list_lost(self.shared.list_lost());
        self.status.set_counters(
            self.half.stats(),
            self.shared.publish_status().as_ref(),
            age,
        );
    }

    fn trace(&self, step: &'static str) {
        #[cfg(feature = "testsupport")]
        if let Some(t) = &self.hooks.trace {
            t(step, self.half.is_armed());
        }
        #[cfg(not(feature = "testsupport"))]
        let _ = (step, &self.hooks);
    }

    fn check(&self) -> Result<(), Stop> {
        self.tick();
        if self.cancel.is_stopped() {
            Err(Stop::Cancelled)
        } else {
            Ok(())
        }
    }
}

// ------------------------------------------------------------------- steps

/// Runs a blocking bucket step on a thread of its own and waits for it in
/// slices, so a stop of the driver is seen within one slice (review m16h S7,
/// the slicing of the S1 drain). A step the stop abandons ends on its own: it
/// only reads the bucket (or writes the tier's own inventory, which a stopped
/// tier refuses) and every call it makes is bounded by the backend's own
/// timeouts. The driver's stop joins such a helper (`strays`).
fn sliced<T: Send + 'static>(
    c: &Ctx,
    step: &'static str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Stop> {
    let (tx, rx) = std::sync::mpsc::channel();
    let helper = std::thread::Builder::new()
        .name(format!("lunixd-step-{step}"))
        .spawn(move || {
            // The waiter may have given up: nothing is lost by a closed channel.
            let _ = tx.send(f());
        })
        .map_err(|e| {
            Stop::Failed(
                step,
                Error::Io(std::io::Error::other(format!(
                    "no thread for the step: {e}"
                ))),
            )
        })?;
    loop {
        match rx.recv_timeout(SLICE) {
            Ok(v) => {
                let _ = helper.join();
                return Ok(v);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Err(stop) = c.check() {
                    // The helper outlives the stop and holds the tier and the
                    // store: the driver's stop joins it, so `Detached` is not
                    // answered while `LOCK` is still held.
                    lock(&c.strays).push(helper);
                    return Err(stop);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Stop::Failed(
                    step,
                    Error::Io(std::io::Error::other("the step panicked")),
                ))
            }
        }
    }
}

fn seed_pass_floor(c: &Ctx) -> Result<PassFloor, Stop> {
    c.check()?;
    let (data, store) = (c.data.clone(), c.store.clone());
    sliced(c, "passfloor", move || {
        lunix_sync::reap::passfloor::seed(&data, &store)
    })?
    .map_err(failed("passfloor"))?;
    c.trace("passfloor");
    Ok(PassFloor(()))
}

/// Starts the index warmer, once, whatever the pass-floor seed does (a 403 on
/// `/gc` must not leave the index lazy forever, review m16h S3). The stop is
/// registered in the call that starts the first one; a warmer that stopped
/// early is replaced by a new one under the same stop.
fn start_warmer(c: &Ctx) -> Result<(), Stop> {
    if c.index.mode() == IndexMode::Complete {
        return Ok(());
    }
    {
        let g = lock(&c.warmer);
        if g.as_ref()
            .is_some_and(|w| !matches!(w.status().phase, WarmPhase::Stopped(_)))
        {
            return Ok(());
        }
    }
    let w = Warmer::start(WarmDeps {
        index: c.index.clone() as Arc<dyn ChunkIndex>,
        backend: c.raw.clone(),
        volume: c.uuid,
        footers: c.segments.clone(),
        space: c.space.clone(),
        authority: Arc::new(c.auth.clone()),
        commits: Arc::new(c.store.clone()),
        codec: c.codec.clone(),
        clock: Arc::clone(&c.clock),
        points: Arc::new(NoWarmPoints),
    })
    .map_err(failed("warm"))?;
    let old = lock(&c.warmer).replace(w);
    drop(old);
    if c.warmer_stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    // Registered in the call that started it.
    let slot = Arc::clone(&c.warmer);
    let registered = c.shared.add_pre_release_step(
        StopStage::Warmer,
        Box::new(move |left| {
            let taken = lock(&slot).take();
            let Some(mut w) = taken else {
                return StepEnd::Idle;
            };
            w.signal_stop();
            if bounded_join("warmer", left, move || w.stop()) {
                StepEnd::Idle
            } else {
                StepEnd::NotIdle
            }
        }),
    );
    if registered.is_err() {
        let taken = lock(&c.warmer).take();
        if let Some(mut w) = taken {
            w.stop();
        }
        return Err(Stop::Failed(
            "warm",
            Error::Refused {
                why: "the pre-release registry is closed: no warmer",
            },
        ));
    }
    c.warmer_stop.store(true, Ordering::SeqCst);
    Ok(())
}

fn warm(c: &Ctx, _: &PassFloor) -> Result<WarmDone, Stop> {
    c.check()?;
    start_warmer(c)?;
    if c.index.mode() == IndexMode::Complete {
        c.trace("warm");
        return Ok(WarmDone(()));
    }
    loop {
        if c.cancel.sleep(SLICE) {
            return Err(Stop::Cancelled);
        }
        let phase = match &*lock(&c.warmer) {
            Some(w) => w.status().phase,
            // The stop took it.
            None => return Err(Stop::Cancelled),
        };
        match phase {
            WarmPhase::Done => break,
            WarmPhase::Stopped(_) => {
                return Err(Stop::Failed(
                    "warm",
                    Error::Refused {
                        why: "the warmer stopped before it finished",
                    },
                ))
            }
            _ => {}
        }
    }
    if c.index.mode() != IndexMode::Complete {
        return Err(Stop::Failed(
            "warm",
            Error::Refused {
                why: "the warmer is done but the index is not complete",
            },
        ));
    }
    c.trace("warm");
    Ok(WarmDone(()))
}

fn inventory(c: &Ctx, _: &WarmDone) -> Result<Inventory, Stop> {
    c.check()?;
    let tier = c.tier.clone();
    sliced(c, "inventory", move || tier.rebuild_inventory_now())?.map_err(failed("inventory"))?;
    c.trace("inventory");
    Ok(Inventory(()))
}

fn scan(c: &Ctx, _: &Inventory) -> Result<(Scanned, Arc<Scanner>), Stop> {
    c.check()?;
    let scanner = Arc::new(Scanner::new(
        Arc::new(BucketReader::new(c.data.clone())),
        Arc::clone(&c.clock),
    ));
    run_scan(c, &scanner)?;
    c.trace("scan");
    Ok((Scanned(()), scanner))
}

/// One scan of the bucket, sliced, and its stamp.
fn run_scan(c: &Ctx, scanner: &Arc<Scanner>) -> Result<(), Stop> {
    let s = Arc::clone(scanner);
    sliced(c, "scan", move || s.run())?.map_err(failed("scan"))?;
    stamp(c);
    count_runs_without_local_file(c, scanner);
    Ok(())
}

/// Fable E4: the index runs the scan listed that have no file here. Space in
/// the bucket that no pass of this host frees (a run is condemned only when
/// the index knows it), never a safety question; the status says how many.
fn count_runs_without_local_file(c: &Ctx, scanner: &Scanner) {
    // A lazy index lists only the runs it fetched: every other listed run
    // would count, and the figure would be wrong until the warm-up ended.
    if c.index.mode() != IndexMode::Complete {
        c.status.set_runs_without_local_file(None);
        return;
    }
    let local: std::collections::BTreeSet<lunix_format::RunId> = match c.index.all_runs() {
        Ok(runs) => runs.into_iter().map(|r| r.id).collect(),
        Err(e) => {
            tracing::warn!(volume = %c.name, error = %e, "the local runs cannot be listed: the count of listed runs with no local file keeps its last value");
            return;
        }
    };
    let missing = scanner
        .view()
        .runs
        .keys()
        .filter(|id| !local.contains(id))
        .count();
    c.status
        .set_runs_without_local_file(Some(u64::try_from(missing).unwrap_or(u64::MAX)));
}

fn stamp(c: &Ctx) {
    match ScanStamp::new(&c.voldir).store(c.clock.now()) {
        Ok(()) => *lock(&c.unstamped) = None,
        Err(e) => {
            // Without the file every poll would find the scan due: the
            // instant of this scan is kept in memory for this tenure.
            *lock(&c.unstamped) = Some(Instant::now());
            tracing::warn!(error = %e, volume = %c.name, "the scan stamp was not written: the next attach scans again");
        }
    }
}

/// True while a scan whose stamp could not be written is younger than the scan
/// interval (real time): the poll does not scan again for it.
fn scanned_unstamped(c: &Ctx) -> bool {
    lock(&c.unstamped).is_some_and(|at| at.elapsed() < c.settings.scan)
}

/// Reads every commit the window and the listing name into the memo (4.4): at
/// the start of a tenure, after a rebuild and after each scan, so a mark finds
/// them without asking. Returns how many commits it covered. A commit the memo lacks is asked for by the mark
/// itself (the memo's reader thread reads it; the mark answers "not read" and
/// is retried), never read under the coordinator mutex.
fn warm_up(c: &Ctx, roots: &Roots, scanner: &Scanner) -> Result<usize, Stop> {
    let read = roots.roots.read().map_err(failed("roots"))?;
    let window = read.window.ok_or(Stop::Failed(
        "roots",
        Error::Refused {
            why: "the authority has no window yet",
        },
    ))?;
    let mut covered = 0usize;
    for seq in &window.fulls {
        c.check()?;
        roots.cached.warm(*seq).map_err(failed("warm-up"))?;
        covered = covered.saturating_add(1);
    }
    if let Some(listed) = scanner.view().commits {
        for seq in listed.keys() {
            c.check()?;
            roots.cached.warm(*seq).map_err(failed("warm-up"))?;
            covered = covered.saturating_add(1);
        }
    }
    Ok(covered)
}

/// Step 5: the roots and the warm-up. Also the first half of a rebuild.
fn roots(c: &Ctx, _: &Scanned, scanner: &Scanner) -> Result<Roots, Stop> {
    c.check()?;
    let auth_state: Arc<dyn AuthorityState> = Arc::new(c.auth.clone());
    let roots = Arc::new(PublishRoots::new(
        Arc::clone(&c.pins),
        auth_state,
        Arc::new(c.store.clone()),
        Arc::new(RemoteCommitStore::new(c.data.clone())),
        Arc::clone(&c.codec),
    ));
    let cached = Arc::new(
        CachedCommits::start(RemoteCommitStore::new(c.data.clone())).map_err(failed("roots"))?,
    );
    let r = Roots { roots, cached };
    let _covered = warm_up(c, &r, scanner)?;
    c.trace("warmup");
    Ok(r)
}

/// Step 6: the reaper and the half over the confirmed claim.
fn build_set(c: &Ctx, scanner: &Arc<Scanner>, r: &Roots) -> Result<RemoteSet, Stop> {
    c.check()?;
    let seams = Arc::new(RealTier {
        segs: Arc::new(c.tier.clone()),
        packs: Arc::new(c.tier.packs()),
    });
    let auth_state: Arc<dyn AuthorityState> = Arc::new(c.auth.clone());
    let lease_view = Arc::new(LeaseView::new(
        Arc::clone(&c.claimed),
        auth_state,
        Arc::clone(&r.roots),
        Arc::clone(scanner),
    ));
    let dir: Arc<dyn VolumeDir> = Arc::new(c.store.clone());
    // The reaper stamps each settle on the authority's clock and the collector
    // reads the not-before time on the view's clock: one base, or a settle
    // time would silently move the not-before time earlier (P3).
    one_clock(c.auth.clock(), &c.clock)?;
    // The stop is registered before the first reaper thread starts.
    register_reaper_stop(c)?;
    let reaper = Arc::new(
        Reaper::builder(
            c.uuid,
            c.data.clone(),
            c.auth.clone(),
            Arc::clone(&c.claimed),
            dir,
        )
        .prep(Arc::new(TierPrep::new(seams.clone(), Arc::new(NoPoints))))
        .points(Arc::new(NoPoints))
        .build()
        .map_err(|e| {
            Stop::Failed(
                "reaper",
                Error::Io(std::io::Error::other(format!(
                    "the reaper did not build: {e}"
                ))),
            )
        })?,
    );
    let wiring = HalfWiring {
        config: c.settings.config().map_err(|e| {
            Stop::Failed(
                "reaper",
                Error::Io(std::io::Error::other(format!("the remote settings: {e}"))),
            )
        })?,
        lease: lease_view,
        open_floor: c.open_floor,
        confirmed_at: c.confirmed_at,
        sender: Arc::new(ReaperSender::new(Arc::clone(&reaper))),
        local: Arc::new(TierLocal::new(seams.clone(), Arc::clone(scanner))),
        heads: Arc::new(
            HeadWorker::start(Arc::new(BucketReader::new(c.data.clone())), seams.clone())
                .map_err(failed("heads"))?,
        ),
        kinds: Arc::new(
            KindWorker::start(Arc::new(BucketKinds::new(
                RemoteCommitStore::new(c.data.clone()),
                Arc::clone(&c.codec),
            )))
            .map_err(failed("kinds"))?,
        ),
        source: Arc::new(SourceWorker::start(seams).map_err(failed("source"))?),
        repair: c.repair.clone(),
        repair_floor: c.repair_floor,
        upload_floor: Arc::clone(&c.upload_floor),
    };
    let half = build_half(&*c.index, wiring).map_err(|e| {
        Stop::Failed(
            "half",
            Error::Io(std::io::Error::other(format!(
                "the half did not build: {e}"
            ))),
        )
    })?;
    let commits: Arc<dyn CommitStore> = Arc::new(RemoteCommits::new(
        Arc::new(c.store.clone()),
        scanner.clone() as Arc<dyn ScannedCommits>,
        Arc::clone(&r.cached) as Arc<dyn BucketCommits>,
    ));
    let packs: Arc<dyn PackStore> = Arc::new(RemotePacks::new(
        c.pack_store.clone(),
        scanner.clone() as Arc<dyn ScannedPacks>,
    ));
    // Listed only once the half stands: a failed build leaves no reaper behind.
    lock(&c.reapers).push(reaper);
    c.trace("half");
    let half: Arc<dyn RemoteHalf> = Arc::new(half);
    #[cfg(feature = "testsupport")]
    let half = match &c.hooks.wrap {
        Some(wrap) => wrap(half),
        None => half,
    };
    Ok(RemoteSet {
        half,
        ports: GcPorts {
            pins: Arc::clone(&r.roots) as Arc<dyn PinSource>,
            commits,
            packs,
        },
        not_before: c.confirmed_at,
        marks: Arc::new(TierMarks {
            segs: c.tier.clone(),
            packs: c.tier.packs(),
        }),
    })
}

/// The tier's delete marks, read without touching them.
struct TierMarks {
    segs: TieredSegments,
    packs: TieredPacks,
}

impl MarkProbe for TierMarks {
    fn stands(&self, obj: ObjectRef) -> bool {
        match obj {
            ObjectRef::Segment(s) => self.segs.delete_marked(s),
            ObjectRef::Pack(p) => self.packs.pack_marked(p),
            // No mark of a run or a commit: nothing is cached for them.
            ObjectRef::Run(_) | ObjectRef::Commit(_) => false,
        }
    }
}

fn register_reaper_stop(c: &Ctx) -> Result<(), Stop> {
    if c.reaper_stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    let (list, half) = (Arc::clone(&c.reapers), Arc::clone(&c.half));
    let engine = c.engine.clone();
    let registered = c.shared.add_pre_release_step(
        StopStage::Reaper,
        Box::new(move |left| stop_reaper(&list, &half, &engine, left)),
    );
    registered.map_err(|_| {
        Stop::Failed(
            "reaper",
            Error::Refused {
                why: "the pre-release registry is closed: no reaper",
            },
        )
    })?;
    c.reaper_stop.store(true, Ordering::SeqCst);
    Ok(())
}

/// The most the stop's drain waits for the coordinator (review m16i S1): the
/// drain is a convenience (what it does not do the next tenure settles), so a
/// coordinator held by a compaction must not use up the stop's bound and leave
/// the shutdown, the joins and the drop proof no time (`NotIdle`, no release).
const DRAIN_CAP: Duration = Duration::from_secs(2);

/// How long the stop's drain waits for the coordinator when `rest` of the
/// stop's bound is left: a quarter of it, never more than [`DRAIN_CAP`].
fn drain_wait(rest: Duration) -> Duration {
    (rest / 4).min(DRAIN_CAP)
}

/// The reaper's stop (design 3.2 step 4): no admit reaches the half (the gate
/// is closed and no admit is inside), every key is settled, and the half and
/// the reaper are dropped (their workers joined) within `left`. Idle only when
/// each part proved it: a DELETE on the wire that did not end is `NotIdle`, and
/// so is a half another thread still held when the bound ended (the drop proof
/// of `Retired::drop_proven`), and then nothing is released.
///
/// The queues are closed (without a join) as soon as the reapers are idle and
/// again, with no wait, when the admit gate could not be closed in time: from
/// then on a late submit or a direct batch (the evidence prune) answers
/// `Closed`, so no DELETE starts after the stop answered (design 4.7; review
/// m16i M1, S4). A batch that started before the close is unsettled, and the
/// second `wait_idle` covers it.
///
/// The results of the reaper are handed to the collector before the half goes
/// (design 3.5 step 4): one drain step through the engine's collector borrow,
/// while GC is still open (`begin_gc_close` has not run). It sends no DELETE
/// and starts no mark, and its wait for the coordinator is capped at
/// [`DRAIN_CAP`] and by what is left of the stop. A drain that does not run
/// (the engine is gone or closed, the coordinator stays held, the map is ahead
/// of the tip: a stop during a cut; plain writes do not move the map) loses
/// nothing that matters: the object stays in
/// the condemned list, and the next tenure settles it (a 404 of the segment
/// clears the entry and its mark; a pack or a run that is no longer listed is
/// dropped from the list for the next scan).
fn stop_reaper(
    list: &Mutex<Vec<Arc<Reaper>>>,
    half: &SwitchHalf,
    engine: &std::sync::Weak<lunix_engine::Engine>,
    left: Duration,
) -> StepEnd {
    // Real time: the waits below are on threads and condvars, not on the
    // volume's clock (which a test moves by hand).
    let started = Instant::now();
    let rest = || left.saturating_sub(started.elapsed());
    // Bounded: an admit hung inside the half (a bucket call that does not
    // return) must not hold the stop past `left`. Nothing is released then.
    if !half.close_admits_within(left) {
        tracing::warn!(
            "an admit did not leave the remote half within the stop's bound: no release"
        );
        // The admit may return later and queue its key: the queues refuse it.
        for r in lock(list).iter() {
            r.close_queue();
        }
        return StepEnd::NotIdle;
    }
    let reapers: Vec<Arc<Reaper>> = lock(list).clone();
    for r in &reapers {
        if !r.wait_idle(rest()) {
            tracing::warn!(
                pending = r.pending(),
                "a bucket DELETE did not end within the stop's bound: no release"
            );
            for r in &reapers {
                r.close_queue();
            }
            return StepEnd::NotIdle;
        }
        // Idle: no submit and no direct batch may start from here on, and one
        // that slipped in between is unsettled and waited for.
        r.close_queue();
        if !r.wait_idle(rest()) {
            tracing::warn!(
                pending = r.pending(),
                "a bucket DELETE started at the stop and did not end within its bound: no release"
            );
            for r in &reapers {
                r.close_queue();
            }
            return StepEnd::NotIdle;
        }
    }
    drop(reapers);
    // Every DELETE has settled and none can start (the gate is closed): the
    // results go to the collector now, or the half's drop loses them.
    if let Some(engine) = engine.upgrade() {
        match engine.gc_drain_remote(drain_wait(rest())) {
            Ok(()) => {}
            // A stop during a cut, or a coordinator held past the drain wait.
            Err(e @ Error::Busy { .. }) => {
                tracing::info!(error = %e, "the remote results were not drained at the stop; the next tenure settles them");
            }
            Err(e) => {
                tracing::warn!(error = %e, "the remote results were not drained at the stop; the next tenure settles them");
            }
        }
    }
    // The half goes (its workers join), then every reaper.
    let parts = half.shutdown();
    let mine = std::mem::take(&mut *lock(list));
    let within = rest();
    let proven = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::clone(&proven);
    let joined = bounded_join("half", within, move || {
        seen.store(parts.drop_proven(within), Ordering::SeqCst);
        drop(mine);
    });
    if joined && proven.load(Ordering::SeqCst) {
        StepEnd::Idle
    } else {
        StepEnd::NotIdle
    }
}

/// The tenure: steps 1 to 7, in order. A step that finished before is not run
/// again: `p` keeps its witness across the retries.
fn tenure(c: &Ctx, p: &mut Progress) -> Result<Live, Stop> {
    // Independent of the seed: the index warms while `/gc` refuses.
    start_warmer(c)?;
    if p.floor.is_none() {
        p.floor = Some(seed_pass_floor(c)?);
    }
    let floor = p.floor.as_ref().expect("set just above");
    if p.warmed.is_none() {
        p.warmed = Some(warm(c, floor)?);
    }
    let warmed = p.warmed.as_ref().expect("set just above");
    if p.inv.is_none() {
        p.inv = Some(inventory(c, warmed)?);
    }
    let inv = p.inv.as_ref().expect("set just above");
    if p.scanned.is_none() {
        p.scanned = Some(scan(c, inv)?);
    }
    let (scanned, scanner) = p.scanned.as_ref().expect("set just above");
    // The witness is kept across retries: one that is older than the scan
    // interval at the arm (a long retry, or a stamp that cannot be read) is
    // not what a mark may stand on (m16hfix NIT).
    if ScanStamp::new(&c.voldir)
        .due(c.clock.now(), c.settings.scan)
        .unwrap_or(true)
    {
        run_scan(c, scanner)?;
        c.trace("rescan");
    }
    let r = roots(c, scanned, scanner)?;
    let set = build_set(c, scanner, &r)?;
    c.check()?;
    c.trace("arm");
    c.half
        .arm(set)
        .map_err(|e| Stop::Failed("arm", Error::Io(std::io::Error::other(e.to_string()))))?;
    c.shared.note_armed();
    tracing::info!(volume = %c.name, "the remote half is armed");
    c.events.event(
        "remote_half_armed",
        serde_json::json!({"epoch": AuthorityState::epoch(&c.auth).0}),
    );
    Ok(Live {
        scanner: Arc::clone(scanner),
        roots: r,
    })
}

/// Waits until `r` is idle, in slices that look at the stop flag, for at most
/// the stop bound.
fn wait_idle_sliced(c: &Ctx, r: &Reaper) -> Result<bool, Stop> {
    let started = Instant::now();
    let bound = c.shared.settings().stop_bound;
    loop {
        c.check()?;
        let left = bound.saturating_sub(started.elapsed());
        if left.is_zero() {
            return Ok(false);
        }
        if r.wait_idle(left.min(SLICE)) {
            return Ok(true);
        }
    }
}

/// Closes the admit gate of the standing half in slices that look at the stop
/// flag, for at most the stop bound (review m16i NIT: a rebuild waiting for a
/// hung admit must not outlast a stop of the driver). False: an admit is still
/// inside when the bound ended.
fn close_admits_sliced(c: &Ctx) -> Result<bool, Stop> {
    let started = Instant::now();
    let bound = c.shared.settings().stop_bound;
    loop {
        c.check()?;
        let left = bound.saturating_sub(started.elapsed());
        if c.half.close_admits_within(left.min(SLICE)) {
            return Ok(true);
        }
        if left <= SLICE {
            return Ok(false);
        }
    }
}

/// A rebuild after a worker died: steps 5 and 6 again, then the offer; the
/// collector's next `adopt_ports` call swaps. The old half's admits close first and its reaper
/// must be idle and settled, so no result is lost at the swap (RC15).
fn rebuild(c: &Ctx, live: &mut Live) -> Result<(), Stop> {
    #[cfg(feature = "testsupport")]
    if c.hooks
        .rebuild_fails
        .as_ref()
        .is_some_and(|f| f.load(Ordering::SeqCst))
    {
        return Err(Stop::Failed(
            "rebuild",
            Error::Refused {
                why: "a test makes the rebuild fail",
            },
        ));
    }
    if !close_admits_sliced(c)? {
        return Err(Stop::Failed(
            "rebuild",
            Error::Refused {
                why: "an admit did not leave the old half",
            },
        ));
    }
    let old: Vec<Arc<Reaper>> = lock(&c.reapers).clone();
    for r in &old {
        if !wait_idle_sliced(c, r)? {
            return Err(Stop::Failed(
                "rebuild",
                Error::Refused {
                    why: "the old reaper did not go idle",
                },
            ));
        }
    }
    let scanned = Scanned(());
    let r = roots(c, &scanned, &live.scanner)?;
    let set = build_set(c, &live.scanner, &r)?;
    match c.half.offer(set) {
        Ok(replaced) => drop(replaced),
        Err(e) => {
            return Err(Stop::Failed(
                "rebuild",
                Error::Io(std::io::Error::other(e.to_string())),
            ))
        }
    }
    live.roots = r;
    Ok(())
}

/// The closed flags of the workers the armed half stands on, and whether a
/// reaper is closed.
fn workers(c: &Ctx, live: &Live) -> (Workers, bool) {
    (
        Workers {
            kinds: c.half.kinds_closed(),
            heads: c.half.stats().heads_closed > 0,
            commit_reads: live.roots.cached.commit_reads_closed() > 0,
        },
        lock(&c.reapers).iter().any(|r| r.is_closed()),
    )
}

/// The worker the half stands on that is gone (the kind reader, a reaper, the
/// HEAD thread a `ConfirmGone` met dead, the commit reader a lookup met dead). `None`
/// when none is. Each flag is of the half or the memo standing now, so a
/// rebuild resets it.
fn gone_why(w: Workers, reaper: bool) -> Option<&'static str> {
    if w.kinds {
        Some("kinds")
    } else if reaper {
        Some("reaper")
    } else if w.heads {
        Some("heads")
    } else if w.commit_reads {
        Some("commit_reads")
    } else {
        None
    }
}

/// Whether the adoption of an offered half clears `closed`: no failed rebuild
/// stands and none of the standing half's workers is gone.
fn may_clear_closed(failures: u32, gone: Option<&'static str>) -> bool {
    failures == 0 && gone.is_none()
}

/// Scans again after a scan, for the commits the new listing names (review
/// m16h S4). False when the driver was stopped.
fn rewarm(c: &Ctx, live: &Live) -> bool {
    match warm_up(c, &live.roots, &live.scanner) {
        Ok(covered) if covered > 0 => c.trace("rewarm"),
        Ok(_) => {}
        Err(Stop::Cancelled) => return false,
        Err(Stop::Failed(step, e)) => {
            tracing::warn!(volume = %c.name, step, error = %e, "the warm-up after a scan failed; the marks ask for the commits themselves");
        }
    }
    true
}

/// True for `gc/<pass:016x>` and nothing else: the one name an evidence prune
/// may delete. `gc/space/...` and every other directory fail.
fn is_evidence_key(key: &str) -> bool {
    key.strip_prefix("gc/").is_some_and(|name| {
        name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The deleter the evidence prune goes through: the reaper, behind a check that
/// every key is an evidence name. The prune is a DELETE outside admit, grace and
/// the marks (design 6, B7), so its keys are confined here and not only by the
/// helper that builds them (review m16i M1): a key of any other kind is refused
/// before the reaper sees it.
struct EvidenceOnly<'a>(&'a dyn RemoteDeleter);

impl RemoteDeleter for EvidenceOnly<'_> {
    fn delete_batch(
        &self,
        fence: &DeleteFence,
        keys: &[RemoteKey],
    ) -> lunix_iface::Result<DeleteReport> {
        if let Some(bad) = keys.iter().find(|k| !is_evidence_key(k.as_str())) {
            tracing::error!(key = %bad.as_str(), "the evidence prune met a key that is not a gc/ evidence name: nothing is deleted");
            return Err(Error::Refused {
                why: "the evidence prune met a key that is not a gc/ evidence name",
            });
        }
        self.0.delete_batch(fence, keys)
    }
}

/// RC16: the bucket keeps the newest [`evidence::KEEP`] `gc/` objects; the
/// oldest beyond that go, [`evidence::PER_PASS`] per call, through the newest
/// reaper (every check of a delete: fence, `Live`, epoch, time) on this
/// thread, so the driver's stop proves none is in flight: the driver's join
/// ends only after this call returns, and the reaper's `wait_idle` counts a
/// direct batch as unsettled while it runs. A closed reaper (a dead worker, or
/// the stop closed its queue) prunes nothing. True while more remain and the
/// last call made progress: the next poll goes on.
fn prune_evidence(c: &Ctx, scanner: &Scanner) -> bool {
    let passes = scanner.view().evidence;
    if passes.len() <= evidence::KEEP {
        return false;
    }
    let Some(reaper) = lock(&c.reapers).last().cloned() else {
        return false;
    };
    if reaper.is_closed() {
        return false;
    }
    // A test point: the prune is about to ask for its fence (a name the tenure
    // never traces, so the order tests are unaffected).
    c.trace("prune");
    let fence = match c.auth.delete_fence(c.claimed.token()) {
        Ok(f) => f,
        Err(e) => {
            tracing::debug!(volume = %c.name, error = %e, "no fence: the evidence prune waits for the next scan");
            return false;
        }
    };
    match evidence::prune(&passes, &EvidenceOnly(&*reaper), &fence) {
        Ok(p) => {
            for pass in &p.deleted {
                let key = lunix_format::paths::gc_pass(*pass)
                    .map_err(Error::from)
                    .and_then(RemoteKey::new);
                match key {
                    Ok(key) => scanner.forget(&key),
                    Err(e) => {
                        tracing::warn!(volume = %c.name, pass, error = %e, "an evidence key does not parse");
                    }
                }
            }
            tracing::debug!(volume = %c.name, deleted = p.deleted.len(), kept = p.kept.len(), over = p.over, "evidence pruned");
            p.over > 0 && !p.deleted.is_empty()
        }
        Err(e) => {
            tracing::warn!(volume = %c.name, error = %e, "the evidence prune failed; it waits for the next scan");
            false
        }
    }
}

fn run(c: &Ctx) {
    // Whatever ends this function answers a waiting `gc --remote-scan`.
    let _desk = DeskGuard(Arc::clone(&c.desk), Arc::clone(&c.compare_desk));
    // The not-before anchor of the compare: this driver's start (re-derived at
    // every start, so a kill mid-wait restarts the clock and never shortens it).
    let started = c.clock.monotonic();
    // Tried again, after a growing pause, until it stands or the driver is
    // stopped. What a try finished is kept for the next one.
    let mut progress = Progress::default();
    let mut tries = 0u32;
    let mut live = loop {
        let before = progress.witnesses();
        match tenure(c, &mut progress) {
            Ok(l) => break l,
            Err(Stop::Cancelled) => return,
            Err(Stop::Failed(step, e)) => {
                tries = tries_after(tries, progress.witnesses() > before);
                tracing::warn!(volume = %c.name, step, error = %e, "the remote half did not come up; it stays unarmed and tries again");
                if c.cancel.sleep(backoff(c.poll, tries)) {
                    return;
                }
                tries = tries.saturating_add(1);
            }
        }
    };
    let mut failures = 0u32;
    let mut scan_failures = 0u32;
    // The next try of a failing periodic scan (real time).
    let mut scan_retry_at: Option<Instant> = None;
    // The closing of the half was written to the audit log (once per episode).
    let mut closed_reported = false;
    // The evidence prune runs after each scan, the tenure's included, and goes
    // on at every poll while it makes progress.
    let mut prune_due = true;
    // The clearing pass: due while the marker stands, paced by the same
    // doubling pause as the other retries.
    let mut lost_next: Option<Instant> = None;
    let mut lost_tries = 0u32;
    // `RemoteStats::unlisted` at the last poll.
    let mut seen_unlisted = 0u64;
    // The tenure came up through `warm`, so the index is `Complete`, and the
    // count of listed runs with no local file was taken by the tenure's scan
    // (`run_scan`) with a whole index. Nothing returns an index to lazy within
    // a tenure: only `replace_pending`, the offline reconcile of an attach,
    // does, before the engine opens; a rebuilt half and a re-adoption leave the
    // index alone. So no poll has a warm-up ending to recount for (kfix X4).
    debug_assert!(
        c.index.mode() == IndexMode::Complete,
        "the driver's tenure runs on a complete index"
    );
    loop {
        if c.cancel.sleep(Duration::from_secs(1)) {
            return;
        }
        let retired = c.half.take_retired();
        if !retired.is_empty() {
            // The reapers before the newest went with their halves. Dropped
            // here, off every mutex (a drop joins the worker).
            let old: Vec<Arc<Reaper>> = {
                let mut list = lock(&c.reapers);
                let keep = list.len().saturating_sub(1);
                list.drain(..keep).collect()
            };
            drop(retired);
            drop(old);
            // A swap happened: the offered half is the standing one now, so the
            // half is no longer closed (not at the offer: until the collector
            // adopted it the old half's workers are the ones `status` reports).
            // Only when the standing half is whole: a failed rebuild, or a
            // worker of the adopted half gone, leaves the flags to the rebuild
            // below, which clears them again at its own swap (review m16ifix S5).
            let (w, reaper) = workers(c, &live);
            if may_clear_closed(failures, gone_why(w, reaper)) {
                // Traced on the transition only: a swap of a half that was not
                // closed clears nothing.
                if c.status.set_closed(false, false) {
                    c.trace("closed_cleared");
                }
            }
        }
        if c.desk.take() {
            // `gc --remote-scan`: this thread is the only one that scans (O8).
            match run_scan(c, &live.scanner) {
                Ok(()) => {
                    scan_failures = 0;
                    scan_retry_at = None;
                    prune_due = true;
                    c.desk.finish(Ok(summarise(&live.scanner.view())));
                    if !rewarm(c, &live) {
                        return;
                    }
                }
                Err(Stop::Cancelled) => return,
                Err(Stop::Failed(_, e)) => c.desk.finish(Err(e.to_string())),
            }
        }
        // The pause of the clearing pass starts over when the operator asks for
        // a compare, and when a collector pass unlists an entry (the proof the
        // clearing pass waits for may just have arrived). Without it the
        // pause would have doubled to its cap while the collector worked.
        let mut restart = false;
        if c.compare_desk.take() {
            restart = true;
            // `gc --bucket-compare`: the same compare as the clearing pass.
            match compare(c, started, true) {
                Ok(r) => c.compare_desk.finish(Ok(r)),
                Err(Stop::Cancelled) => return,
                Err(Stop::Failed(_, e)) => c.compare_desk.finish(Err(e.to_string())),
            }
        }
        let unlisted = c.half.stats().unlisted;
        if unlisted > seen_unlisted {
            restart = true;
        }
        seen_unlisted = unlisted;
        if restart {
            lost_tries = 0;
            lost_next = None;
        }
        if c.shared.list_lost() && lost_next.is_none_or(|at| Instant::now() >= at) {
            match compare(c, started, true) {
                Ok(r) if r.cleared || !r.list_lost => {
                    lost_tries = 0;
                    lost_next = None;
                }
                Ok(r) => match r.not_before_ms {
                    // Before the not-before time nothing can be repaired or
                    // cleared: the next pass is the one just after it, and
                    // the pause does not grow while the time runs. The
                    // compare returns `Some` only for a positive time left,
                    // so this never polls a full LIST every `poll`.
                    Some(ms) => {
                        let wait = Duration::from_millis(ms);
                        lost_next = Instant::now().checked_add(wait.saturating_add(c.poll));
                    }
                    // The pause doubles from `poll` up to MAX_BACKOFF.
                    None => {
                        lost_tries = lost_tries.saturating_add(1);
                        lost_next = Instant::now().checked_add(backoff(c.poll, lost_tries));
                    }
                },
                Err(Stop::Cancelled) => return,
                Err(Stop::Failed(step, e)) => {
                    if lost_tries == 0 {
                        tracing::warn!(volume = %c.name, step, error = %e, "the clearing pass failed; tried again after a growing pause");
                    }
                    lost_tries = lost_tries.saturating_add(1);
                    lost_next = Instant::now().checked_add(backoff(c.poll, lost_tries));
                }
            }
        }
        let waiting = scan_retry_at.is_some_and(|at| Instant::now() < at) || scanned_unstamped(c);
        match ScanStamp::new(&c.voldir).due(c.clock.now(), c.settings.scan) {
            Ok(true) if !waiting => match run_scan(c, &live.scanner) {
                Ok(()) => {
                    scan_failures = 0;
                    scan_retry_at = None;
                    prune_due = true;
                    if !rewarm(c, &live) {
                        return;
                    }
                }
                Err(Stop::Cancelled) => return,
                Err(Stop::Failed(_, e)) => {
                    let pause = backoff(Duration::from_secs(1), scan_failures);
                    scan_retry_at = Instant::now().checked_add(pause);
                    if scan_failures == 0 {
                        tracing::warn!(volume = %c.name, error = %e, "the periodic scan failed; tried again after a growing pause");
                    }
                    scan_failures = scan_failures.saturating_add(1);
                }
            },
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(volume = %c.name, error = %e, "the scan stamp cannot be read");
            }
        }
        if prune_due {
            prune_due = prune_evidence(c, &live.scanner);
        }
        let (w, reaper) = workers(c, &live);
        c.status.set_workers(w);
        let forced = forced_rebuild(c);
        if failures < 2 && !c.half.offer_pending() && (forced || gone_why(w, reaper).is_some()) {
            tracing::error!(volume = %c.name, "a worker of the remote half is gone: the half is rebuilt");
            if !closed_reported {
                closed_reported = true;
                c.status.set_closed(true, false);
                c.events.event(
                    "remote_half_closed",
                    serde_json::json!({"why": gone_why(w, reaper).unwrap_or("requested")}),
                );
            }
            match rebuild(c, &mut live) {
                Ok(()) => {
                    failures = 0;
                    closed_reported = false;
                }
                Err(Stop::Cancelled) => return,
                Err(Stop::Failed(step, e)) => {
                    failures += 1;
                    // Two failures: the half stays closed until the next attach,
                    // so `remote_cannot_free()` stays true and compaction is off
                    // (space, not safety).
                    c.status.set_closed(true, failures >= 2);
                    tracing::error!(volume = %c.name, step, error = %e, failures, "the rebuild of the remote half failed");
                    if failures == 2 {
                        c.events.event(
                            "remote_compaction_off",
                            serde_json::json!({"why": "the remote half could not be rebuilt twice", "until": "the next attach"}),
                        );
                    }
                }
            }
        }
        c.refresh();
        c.refresh_tier();
    }
}

/// The reaper's settle stamps and the collector's `GcView` must read one
/// clock object (P3); a half built over two would compare times of different
/// bases. Refused, fail closed.
fn one_clock(reaper: &Arc<dyn Clock>, view: &Arc<dyn Clock>) -> Result<(), Stop> {
    if Arc::ptr_eq(reaper, view) {
        Ok(())
    } else {
        Err(Stop::Failed(
            "reaper",
            Error::Io(std::io::Error::other(
                "the reaper and the collector's view read different clocks",
            )),
        ))
    }
}

/// A test asked for a rebuild (the next poll finds a worker gone).
fn forced_rebuild(c: &Ctx) -> bool {
    #[cfg(feature = "testsupport")]
    if let Some(f) = &c.hooks.rebuild {
        return f.swap(false, Ordering::SeqCst);
    }
    #[cfg(not(feature = "testsupport"))]
    let _ = c;
    false
}

// ------------------------------------------------- the compare (M17 A2)

/// The repair generation the compare asks under. The collector asks for the
/// entries of its own list and the compare skips those, so the two never ask
/// for one object.
const COMPARE_GEN: Gen = Gen(u64::MAX);

/// The generation the compare asks under for an object whose `Done` was
/// contradicted by the pass's own HEAD `bumps` times (M1 b). A new generation
/// makes the publisher start the repair afresh, so a cached answer of an
/// earlier loss of the same key is never read as the proof. Per object: one
/// contradicted `Done` restarts that object's repair only.
fn compare_gen(bumps: u64) -> Gen {
    Gen(COMPARE_GEN.0.saturating_sub(bumps))
}

/// What the compare keeps of one object it asked the publisher for.
#[derive(Clone, Copy, Debug, Default)]
struct Ask {
    /// The generation of the last ask.
    gen: Option<Gen>,
    /// How often a `Done` for it was contradicted by a pass's own HEAD.
    bumps: u64,
}

/// What the compare knows of one local sealed object.
#[derive(Clone, Copy, Debug)]
struct Local {
    obj: ObjectRef,
    id: lunix_format::ObjId,
    size: u64,
}

impl Local {
    fn key(&self) -> Result<RemoteKey, Error> {
        let name = match self.obj {
            ObjectRef::Segment(i) => lunix_format::paths::segment(i),
            ObjectRef::Pack(i) => lunix_format::paths::map_pack(i),
            ObjectRef::Run(i) => lunix_format::paths::index_run(i),
            ObjectRef::Commit(_) => {
                return Err(Error::Invalid {
                    why: "a commit is not a sealed object of the compare",
                })
            }
        };
        RemoteKey::new(name)
    }

    fn listed_size(&self, inv: &ObjectInventory) -> Option<u64> {
        let map = match self.obj {
            ObjectRef::Segment(_) => &inv.segments,
            ObjectRef::Pack(_) => &inv.packs,
            ObjectRef::Run(_) | ObjectRef::Commit(_) => &inv.runs,
        };
        map.get(&self.id).copied()
    }
}

/// Every local sealed object: segments and map packs with a local file, and
/// the index runs of the local index. Nothing is read from an index entry or a
/// mark: this needs none (M4).
fn local_objects(c: &Ctx) -> Result<Vec<Local>, Error> {
    local_objects_of(&c.store, &*c.index)
}

/// [`local_objects`] over the two stores it reads (a test passes a plain
/// volume).
fn local_objects_of(
    store: &(impl SegmentStore + PackRead),
    index: &impl ChunkIndex,
) -> Result<Vec<Local>, Error> {
    let mut out = Vec::new();
    for s in SegmentStore::list_local(store)? {
        out.push(Local {
            obj: ObjectRef::Segment(s.seg),
            id: s.seg,
            size: s.size_bytes,
        });
    }
    for p in PackRead::list_packs(store)? {
        out.push(Local {
            obj: ObjectRef::Pack(p.pack),
            id: p.pack,
            size: p.size_bytes,
        });
    }
    for r in index.all_runs()? {
        out.push(Local {
            obj: ObjectRef::Run(r.id),
            id: r.id,
            size: r.size_bytes,
        });
    }
    Ok(out)
}

/// The objects a standing list entry covers: the collector owns them (its own
/// HEAD, repair and DELETE rules). A list that cannot be used covers nothing:
/// the compare then asks for more proof, never less.
fn listed_objects(c: &Ctx) -> Result<std::collections::BTreeSet<ObjectRef>, Error> {
    Ok(match c.store.condemned_state()? {
        CondemnedState::Absent | CondemnedState::Invalid => Default::default(),
        CondemnedState::List(f) => lunix_gc::CondemnedList::from_file(&f)
            .map(|l| l.entries.keys().copied().collect())
            .unwrap_or_default(),
    })
}

impl Ctx {
    /// A crash point of the clearing pass: the process crash point and the
    /// test stop. `Err` stops the driver as a kill would.
    fn lost_point(&self, name: &'static str) -> Result<(), Stop> {
        #[cfg(feature = "testsupport")]
        if let Some(h) = &self.hooks.lost_stop {
            if h(name) {
                self.cancel.stop();
                return Err(Stop::Cancelled);
            }
        }
        let _ = name;
        Ok(())
    }
}

/// What the compare knows besides the local objects: the LIST, the standing
/// list, the objects above the published tip and this tenure's epoch.
struct Known<'a> {
    inv: &'a ObjectInventory,
    listed: &'a std::collections::BTreeSet<ObjectRef>,
    above: &'a std::collections::BTreeSet<ObjectRef>,
    epoch: u64,
}

/// The classification of the compare, for each local sealed object: on the
/// bucket at the local size (the LIST, else a HEAD), awaiting first
/// publication (of this tenure's epoch, or named only by a commit above the
/// published tip), or not accounted for. A LIST absence is confirmed by a HEAD
/// first (a listing can lag). Only a HEAD that says absent or another size
/// makes an object `missing` (the publisher is asked); an object a standing
/// list entry covers that the bucket lacks is the collector's to resolve, so
/// it blocks the clear and is never asked of the publisher (M1 a: a claim is
/// not proof, the entry covers nothing the bucket does not show). A HEAD error
/// concludes nothing and leaves the object unaccounted. Counts go to `out`;
/// `stopped` is looked at between HEADs.
fn account(
    local: &[Local],
    known: &Known<'_>,
    head: &dyn Fn(&Local) -> Result<Option<u64>, Error>,
    stopped: &dyn Fn() -> bool,
    volume: &str,
    out: &mut BucketCompare,
) -> Vec<Local> {
    let mut absent: Vec<Local> = Vec::new();
    for o in local {
        if o.listed_size(known.inv) == Some(o.size) {
            out.on_bucket += 1;
        } else if o.id.epoch() == known.epoch || known.above.contains(&o.obj) {
            out.this_tenure += 1;
        } else {
            absent.push(*o);
        }
    }
    let mut missing: Vec<Local> = Vec::new();
    for o in absent {
        if stopped() {
            // The driver is stopping: nothing more is concluded.
            out.unaccounted += 1;
            continue;
        }
        match head(&o) {
            Ok(Some(n)) if n == o.size => out.on_bucket += 1,
            // Absent, or another size under the id; the collector owns a
            // listed one.
            Ok(_) if known.listed.contains(&o.obj) => {
                out.listed += 1;
                out.unaccounted += 1;
            }
            Ok(_) => missing.push(o),
            Err(e) => {
                tracing::warn!(volume, obj = ?o.obj, error = %e, "the compare's HEAD failed: the object stays unaccounted");
                out.unaccounted += 1;
            }
        }
    }
    missing
}

/// Objects missing from the bucket, confirmed by HEAD, with no marker
/// standing are an out-of-band loss: the compare writes the marker.
fn marks_loss(stands: bool, missing: &[Local]) -> bool {
    !stands && !missing.is_empty()
}

/// Asks the publisher to put back each segment or map pack of `missing` under
/// the object's own generation (`asked`); an index run waits for the FULL that
/// names it again. Every object of `missing` was found absent (or at another
/// size) by this pass's own HEAD, so a `Done` is an answer of an earlier loss
/// of the key (the publisher caches it per generation) and is never accounted
/// here: it counts as still repairing and that object's next ask goes out under
/// a new generation, so the next pass's LIST or HEAD is the proof (M1 b).
fn ask_repairs(
    missing: &[Local],
    repair: Option<&dyn lunix_gc::remote::ports::RepairSink>,
    not_before: Duration,
    asked: &mut std::collections::BTreeMap<ObjectRef, Ask>,
    out: &mut BucketCompare,
) {
    for o in missing {
        let answer = match (o.obj, repair) {
            (ObjectRef::Segment(_) | ObjectRef::Pack(_), Some(r)) => {
                let ask = asked.entry(o.obj).or_default();
                let gen = compare_gen(ask.bumps);
                ask.gen = Some(gen);
                r.repair(o.obj, gen, not_before)
            }
            (ObjectRef::Segment(_) | ObjectRef::Pack(_), None) => RepairAnswer::Pending,
            (ObjectRef::Run(_) | ObjectRef::Commit(_), _) => {
                out.unaccounted += 1;
                continue;
            }
        };
        match answer {
            RepairAnswer::Done => {
                if let Some(ask) = asked.get_mut(&o.obj) {
                    ask.bumps = ask.bumps.saturating_add(1);
                }
                out.repairing += 1;
            }
            RepairAnswer::Pending => out.repairing += 1,
            RepairAnswer::Lost => out.lost += 1,
        }
    }
}

/// The compare's asks of the publisher that are no longer missing (the object
/// is on the bucket, listed by the collector, or above the tip) are
/// withdrawn: a queued repair of a key the collector now owns could otherwise
/// end in a loss when the key is legitimately deleted on both sides (S3).
fn withdraw_asks(
    asked: &mut std::collections::BTreeMap<ObjectRef, Ask>,
    missing: &[Local],
    repair: Option<&dyn lunix_gc::remote::ports::RepairSink>,
) {
    let still: std::collections::BTreeSet<ObjectRef> = missing.iter().map(|o| o.obj).collect();
    asked.retain(|obj, ask| {
        if still.contains(obj) {
            return true;
        }
        if let (Some(r), Some(gen)) = (repair, ask.gen) {
            r.withdraw(*obj, gen);
        }
        false
    });
}

/// What a commit names, split by what the name proves.
///
/// `introduced`: the commit seals these objects (a FULL's new segments, map
/// packs and index runs): above the tip they await first publication.
/// `referenced`: the commit only points at them. `Delta.refs` is "referenced
/// objects" in the format (on-disk-formats.md 10.4), not "introduced": no
/// writer of a DELTA exists in v1 and nothing says a ref is a first mention,
/// so a ref may name a segment an earlier, pruned commit introduced. It
/// therefore feeds the published side only: the cost of a ref that does
/// introduce something is a needless HEAD, never a missed repair.
#[derive(Debug, Default, PartialEq, Eq)]
struct Named {
    introduced: Vec<ObjectRef>,
    referenced: Vec<ObjectRef>,
}

/// Every sealed object a commit names. Exhaustive: a new commit kind or ref
/// kind must say what it names (a kind that names objects and is missed here
/// would hide an object that waits for publication, or hand one a HEAD it
/// does not need). A ref this code cannot place is an error, not a skip: a
/// name dropped on the published side makes an object look unpublished.
fn named_objects(commit: &lunix_format::commit::Commit) -> Result<Named, Error> {
    use lunix_format::commit::{Commit, RefKind};
    match commit {
        Commit::Full(f) => Ok(Named {
            introduced: f
                .new_segments
                .iter()
                .map(|&s| ObjectRef::Segment(s))
                .chain(f.map_packs.iter().map(|&p| ObjectRef::Pack(p)))
                .chain(f.map_root.pack.map(ObjectRef::Pack))
                .chain(f.index_packs.iter().map(|&r| ObjectRef::Run(r)))
                .collect(),
            referenced: Vec::new(),
        }),
        Commit::Delta(d) => {
            let mut referenced = Vec::with_capacity(d.refs.len());
            for r in &d.refs {
                match r.kind {
                    RefKind::Segment => {
                        let id =
                            lunix_format::ObjId::from_raw(r.id).map_err(|_| Error::Corrupt {
                                what: "commit",
                                detail: "a delta names an invalid segment id",
                            })?;
                        referenced.push(ObjectRef::Segment(id));
                    }
                    RefKind::Journal => {
                        return Err(Error::Unsupported {
                            what: "a journal ref in a DELTA",
                        })
                    }
                }
            }
            Ok(Named {
                introduced: Vec::new(),
                referenced,
            })
        }
        Commit::Epoch(_) | Commit::Config(_) | Commit::Transfer(_) => Ok(Named::default()),
    }
}

/// The objects named ONLY by local commits above the published tip: they are
/// awaiting first publication whatever epoch their ids carry (a backlog, a set
/// aside orphan of an earlier life that a cut now names). An object a retained
/// commit at or below the tip also names is not among them: a new root can
/// keep pointing at a pack or a run an older FULL names, and those are
/// published (the bucket must show them: LIST or HEAD is the proof, N1). A
/// commit deleted between the list and the read is below the chain floor.
/// Only a commit's `introduced` names can be above; a DELTA's refs count as
/// published whatever its position (see [`Named`]). An undecodable retained
/// commit fails the whole compare (fail-closed).
fn above_tip_of(
    store: &impl CommitStore,
    codec: &dyn CommitCodec,
    tip: Option<lunix_format::CommitSeq>,
) -> Result<std::collections::BTreeSet<ObjectRef>, Error> {
    let floor = tip.map_or(0, |t| t.0.saturating_add(1));
    let mut above = std::collections::BTreeSet::new();
    let mut published = std::collections::BTreeSet::new();
    for info in CommitStore::list(store)? {
        let bytes = match CommitStore::get(store, info.seq) {
            Ok(b) => b,
            Err(Error::NotFound { .. }) => continue,
            Err(e) => return Err(e),
        };
        let names = named_objects(&codec.open_commit(info.seq, &bytes)?)?;
        published.extend(names.referenced);
        if info.seq.0 < floor {
            published.extend(names.introduced);
        } else {
            above.extend(names.introduced);
        }
    }
    above.retain(|o| !published.contains(o));
    Ok(above)
}

fn above_tip(
    c: &Ctx,
    tip: Option<lunix_format::CommitSeq>,
) -> Result<std::collections::BTreeSet<ObjectRef>, Error> {
    above_tip_of(&c.store, &*c.codec, tip)
}

/// The compare of the local sealed objects with the bucket (design 2.3
/// "Clearing pass"), run by the driver thread only.
///
/// One complete LIST of `segments/`, `map/` and `index/`; no index and no
/// mark. Every local sealed object must be **accounted for**: on the bucket at
/// the local size; awaiting first publication (an id of this tenure's epoch:
/// the publisher uploads it); covered by a standing list entry (the collector
/// owns it); or put back by the publisher and confirmed. A LIST absence is
/// confirmed by a HEAD first (a listing can lag). A segment or map pack the
/// bucket lacks is asked of the publisher (`repair`, under the same authority
/// checks as the collector's); an index run it lacks waits for the FULL that
/// names it again. `started + F` (F the shared remote grace floor) is the
/// not-before time: nothing is repaired or cleared before it.
///
/// With the marker standing, every object accounted, the repair queue empty
/// and the LIST complete, `clear` removes the marker (`gc.lost.before_clear`,
/// `gc.lost.after_clear`). A compare that finds objects missing with no marker
/// standing writes the marker (an out-of-band loss, S6): the dedup floor rises
/// at once, and the evictor, the distrust and the detach answer follow the
/// marker from the next read on.
/// Milliseconds left before `not_before`, `None` once it passed. Rounded up: a
/// remainder under 1 ms is still before the time and must not read as
/// `Some(0)`, which the clearing pause treats as "wait no time" and would
/// poll a full LIST on.
fn not_before_left_ms(not_before: Duration, now: Duration) -> Option<u64> {
    not_before
        .checked_sub(now)
        .filter(|d| !d.is_zero())
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1))
}

fn compare(c: &Ctx, started: Duration, clear: bool) -> Result<BucketCompare, Stop> {
    c.check()?;
    let epoch = AuthorityState::epoch(&c.auth).0;
    let not_before = started.saturating_add(c.repair_floor);
    let now = c.clock.monotonic();
    let mut out = BucketCompare {
        not_before_ms: not_before_left_ms(not_before, now),
        ..BucketCompare::default()
    };
    // The published tip first: an object a commit above it names is awaiting
    // publication, and the LIST read after it cannot lack one the tip names.
    let above = above_tip(c, AuthorityState::authority_tip(&c.auth)).map_err(failed("compare"))?;
    let reader = BucketReader::new(c.data.clone());
    let inv = {
        let (r, cancel) = (reader.clone(), Arc::clone(&c.cancel));
        sliced(c, "compare-list", move || {
            r.inventory(&|| cancel.is_stopped())
        })?
        .map_err(failed("compare"))?
    };
    out.complete = true;
    let local = local_objects(c).map_err(failed("compare"))?;
    let listed = listed_objects(c).map_err(failed("compare"))?;
    out.local = u64::try_from(local.len()).unwrap_or(u64::MAX);
    // 1-2. what the LIST, the list, the epoch and a HEAD account for. The
    // HEADs are bucket calls: the whole step runs on a helper.
    let (counted, missing) = {
        let (r, volume, inv, local, listed) =
            (reader.clone(), c.name.clone(), inv, local.clone(), listed);
        let cancel = Arc::clone(&c.cancel);
        sliced(c, "compare-head", move || {
            let mut counted = BucketCompare::default();
            let missing = account(
                &local,
                &Known {
                    inv: &inv,
                    listed: &listed,
                    above: &above,
                    epoch,
                },
                &|o| o.key().and_then(|k| r.head(&k)),
                &|| cancel.is_stopped(),
                &volume,
                &mut counted,
            );
            (counted, missing)
        })?
    };
    c.check()?;
    out.on_bucket = counted.on_bucket;
    out.this_tenure = counted.this_tenure;
    out.listed = counted.listed;
    out.unaccounted = counted.unaccounted;
    // 3. what the bucket lacks: an out-of-band loss with no marker is the
    // marker's own trigger.
    let mut stands = c.store.list_lost().map_err(failed("compare"))?;
    if marks_loss(stands, &missing) {
        c.store.mark_list_lost().map_err(failed("compare"))?;
        c.index
            .set_dedup_floor_epoch(epoch)
            .map_err(failed("compare"))?;
        c.status.set_list_lost(true);
        stands = true;
        out.marked = true;
        tracing::error!(
            volume = %c.name,
            missing = missing.len(),
            "the compare found local objects the bucket lacks: the lost-list marker is written"
        );
        c.events.event(
            "gc_lost_marked",
            serde_json::json!({"missing": u64::try_from(missing.len()).unwrap_or(u64::MAX)}),
        );
    }
    {
        let mut asked = lock(&c.compare_asked);
        withdraw_asks(&mut asked, &missing, c.repair.as_deref());
        ask_repairs(
            &missing,
            c.repair.as_deref(),
            not_before,
            &mut asked,
            &mut out,
        );
    }
    // 4. Clear.
    let drained = c.half.stats().repairs_pending == 0;
    let accounted = out.unaccounted == 0 && out.repairing == 0 && out.lost == 0;
    if clear && stands && accounted && drained && out.not_before_ms.is_none() {
        c.lost_point("gc.lost.before_clear")?;
        lunix_iface::crashpoint!("gc.lost.before_clear");
        c.store.clear_list_lost().map_err(failed("compare"))?;
        lunix_iface::crashpoint!("gc.lost.after_clear");
        c.status.set_list_lost(false);
        out.cleared = true;
        stands = false;
        tracing::info!(volume = %c.name, local = out.local, "the lost-list marker is cleared: every local sealed object is accounted for");
        c.events.event(
            "gc_lost_cleared",
            serde_json::json!({"local": out.local, "on_bucket": out.on_bucket}),
        );
        c.lost_point("gc.lost.after_clear")?;
    }
    out.list_lost = stands;
    Ok(out)
}

// ------------------------------------------------------------------- start

/// What the attach hands the driver, besides the stack.
pub(super) struct Start {
    pub(super) claimed: Arc<Claimed>,
    pub(super) confirmed_at: Duration,
    pub(super) raw: Backend,
    pub(super) settings: RemoteGcSettings,
    pub(super) poll: Duration,
    pub(super) hooks: HalfHooks,
    pub(super) events: Arc<dyn EventSink>,
}

/// The first id this engine instance could allocate (design seam S8): the
/// allocator's own floor, latched before its first id (`IdAllocator::open_floor`,
/// which `allocate` latches first). Not read from the FULLs: by the time the
/// driver starts a cut may have named ids the engine allocated since, and a
/// floor above an id of the engine's own in-flight output would release it as
/// an earlier owner's orphan (review m16h S5). A floor the allocator cannot
/// tell (zero) refuses the half.
fn open_floor(stack: &VolumeStack) -> Result<OpenFloor, StackError> {
    let raw = VolumeDir::ids(&stack.store).open_floor();
    OpenFloor::try_from(raw)
        .map_err(|_| invalid("the id allocator cannot tell its open floor: no remote half"))
}

/// Starts the remote driver of an attached backend volume. The dedup scope is
/// asserted to be the lease's epoch first (review 55 S7, runF S9): the half is
/// never armed over an index that dedups below the token.
///
/// # Errors
/// The scope is not the lease's epoch, the floor cannot be read, the thread did
/// not start or the pre-release registry is closed.
pub(super) fn start_remote_gc(
    stack: &VolumeStack,
    s: Start,
) -> std::result::Result<(), StackError> {
    #[cfg(feature = "testsupport")]
    if s.hooks.disabled {
        return Ok(());
    }
    let Some(remote) = stack.remote.as_ref() else {
        return Ok(());
    };
    let Some(tier) = remote.tier() else {
        return Ok(());
    };
    let shared = remote.shared();
    let epoch = AuthorityState::epoch(shared.authority());
    if stack.index.dedup_scope() != epoch.0 {
        return Err(invalid(format!(
            "the dedup scope {} is not the lease epoch {}: no remote half",
            stack.index.dedup_scope(),
            epoch.0
        )));
    }
    let half = shared.half();
    if half.is_armed() {
        return Err(invalid("the remote half is already armed"));
    }
    // A repair's put and loss reach the audit log (`gc_repair_put`,
    // `gc_repair_lost`) through the driver's own sink.
    if !shared.set_repair_events(Arc::new(crate::audit::RepairAudit(Arc::clone(&s.events)))) {
        return Err(invalid(
            "the publisher is not in place: its repairs would not be audited",
        ));
    }
    let floor = open_floor(stack)?;
    #[cfg(feature = "testsupport")]
    let confirmed_at = s.confirmed_at.saturating_add(s.hooks.confirm_delay);
    #[cfg(not(feature = "testsupport"))]
    let confirmed_at = s.confirmed_at;
    let name = stack
        .voldir
        .file_name()
        .map_or_else(|| "volume".to_owned(), |n| n.to_string_lossy().into_owned());
    let cancel = Arc::new(Cancel::default());
    let strays: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let ctx = Arc::new(Ctx {
        uuid: stack.desc.volume_uuid,
        name: name.clone(),
        data: remote.data().clone(),
        raw: s.raw,
        auth: shared.authority().clone(),
        claimed: s.claimed,
        store: stack.store.clone(),
        index: Arc::clone(&stack.index),
        space: Arc::clone(&stack.space),
        codec: stack.crypto.meta().clone(),
        tier,
        segments: Arc::clone(&stack.tier_switches.segments),
        pack_store: Arc::clone(&stack.tier_switches.pack_store),
        pins: stack.add.switches.pins.clone(),
        clock: Arc::clone(&stack.clock),
        half,
        engine: Arc::downgrade(&stack.engine),
        shared: Arc::clone(&shared),
        settings: s.settings,
        open_floor: floor,
        confirmed_at,
        poll: s.poll,
        hooks: s.hooks,
        voldir: stack.voldir.clone(),
        repair: Some(shared.repair_sink()),
        repair_floor: crate::config::gc_remote_grace_floor(
            remote.data().asynch().config(),
            shared.authority().config().skew_allowance,
        ),
        upload_floor: {
            let cfg = remote.data().asynch().config().clone();
            let skew = shared.authority().config().skew_allowance;
            Arc::new(move |bytes| crate::config::gc_remote_upload_floor(&cfg, skew, bytes))
        },
        reapers: shared.reaper_list(),
        reaper_stop: std::sync::atomic::AtomicBool::new(false),
        compare_asked: Mutex::new(std::collections::BTreeMap::new()),
        warmer_stop: std::sync::atomic::AtomicBool::new(false),
        warmer: Arc::new(Mutex::new(None)),
        cancel: Arc::clone(&cancel),
        status: Arc::clone(shared.status()),
        desk: Arc::clone(shared.scan_desk()),
        compare_desk: Arc::clone(shared.compare_desk()),
        events: s.events,
        refreshed: Mutex::new(None),
        unstamped: Mutex::new(None),
        strays: Arc::clone(&strays),
    });
    let thread_ctx = Arc::clone(&ctx);
    // Before the thread exists: a detach that comes first must find the half
    // unarmed and say so (C1).
    shared.note_driver_started();
    let handle: JoinHandle<()> = std::thread::Builder::new()
        .name(format!("lunixd-remote-{name}"))
        .spawn(move || run(&thread_ctx))
        .map_err(|e| {
            shared.note_armed();
            invalid(format!("the remote driver did not start: {e}"))
        })?;
    // Registered in the call that started it. The driver goes first at the
    // stop, so nothing new is armed behind the other stops.
    let handle = Arc::new(Mutex::new(Some(handle)));
    let early_cancel = Arc::clone(&cancel);
    shared.set_driver_cancel(Box::new(move || early_cancel.stop()));
    let (stop_cancel, stop_handle) = (Arc::clone(&cancel), Arc::clone(&handle));
    let stop_strays = Arc::clone(&strays);
    let registered = shared.add_pre_release_step(
        StopStage::Driver,
        Box::new(move |left| {
            let began = Instant::now();
            stop_cancel.stop();
            let taken = lock(&stop_handle).take();
            let driver_ended = taken.is_none_or(|h| {
                bounded_join("remote-driver", left, move || {
                    if h.join().is_err() {
                        tracing::error!("the remote driver panicked");
                    }
                })
            });
            // The step helpers the driver left behind are joined within what
            // is left, so a call that ends at once frees `LOCK` before
            // `Detached` is answered. A call that does not end (a held bucket
            // request) is skipped and does not hold the release back: it only
            // reads, and the volume stays locked until it returns (m16h S7).
            let helpers = std::mem::take(&mut *lock(&stop_strays));
            if !helpers.is_empty() {
                bounded_join(
                    "remote-step-helpers",
                    // A quarter of what is left: the stops after the driver
                    // (reaper, evictor) need the rest of the bound.
                    left.saturating_sub(began.elapsed()) / 4,
                    move || {
                        for h in helpers {
                            let _ = h.join();
                        }
                    },
                );
            }
            if driver_ended {
                StepEnd::Idle
            } else {
                StepEnd::NotIdle
            }
        }),
    );
    if registered.is_err() {
        cancel.stop();
        let taken = lock(&handle).take();
        if let Some(h) = taken {
            let _ = h.join();
        }
        return Err(invalid(
            "the pre-release registry is closed: no remote driver",
        ));
    }
    Ok(())
}

#[cfg(all(test, feature = "testsupport"))]
#[path = "remotegc_tests.rs"]
mod tests;

#[cfg(all(test, feature = "testsupport"))]
#[path = "clearing_tests.rs"]
mod clearing_tests;
