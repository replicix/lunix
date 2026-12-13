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
//! 7. `SwitchHalf::arm`, which stores the set: the collector's first `ports`
//!    call adopts it and samples the half's `confirmed_at` there.
//!
//! Until step 7 every admit is `Later`. The driver then polls the closed state
//! of the half's workers once a second, scans again when the stamp says it is
//! due, and rebuilds the half (the same steps 5 and 6, then
//! [`SwitchHalf::offer`]; the collector's next `ports` call swaps) when a worker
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
use lunix_format::commit::Commit;
use lunix_format::{ObjId, VolumeUuid};
use lunix_gc::condemned::ObjectRef;
use lunix_gc::remote::commit_store::{BucketCommits, RemoteCommits, ScannedCommits};
use lunix_gc::remote::config::{
    ConfigError, RemoteConfig, RemoteGetRate, DEFAULT_REMOTE_GRACE, DEFAULT_REMOTE_SCAN,
};
use lunix_gc::remote::epoch::OpenFloor;
use lunix_gc::remote::packs::{RemotePacks, ScannedPacks};
use lunix_gc::remote::ports::RemoteHalf;
use lunix_iface::clock::Clock;
use lunix_iface::crypto::CommitCodec;
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_iface::store::{CommitStore, PackStore, PinSource, VolumeDir};
use lunix_iface::sync::AuthorityState;
use lunix_iface::Error;
use lunix_s3::Backend;
use lunix_sync::chain::{Claimed, RemoteCommitStore};
use lunix_sync::import::{NoWarmPoints, WarmDeps, WarmPhase, Warmer};
use lunix_sync::lease::Authority;
use lunix_sync::reap::half::{
    build_half, CachedCommits, HalfWiring, HeadWorker, KindWorker, LeaseView, RealTier,
    ReaperSender, SourceWorker, TierLocal, TierPrep,
};
use lunix_sync::reap::kinds::BucketKinds;
use lunix_sync::reap::scan::{BucketReader, ScanStamp, Scanner};
use lunix_sync::reap::switch::{GcPorts, MarkProbe, RemoteSet, SwitchHalf};
use lunix_sync::reap::window::PublishRoots;
use lunix_sync::reap::{NoPoints, Reaper};

use super::detach::{bounded_join, RemoteShared, StepEnd, StopStage};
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
    /// Called at every step of the tenure with its name and whether the half
    /// was armed at that moment.
    #[cfg(feature = "testsupport")]
    #[allow(clippy::type_complexity, reason = "a test callback")]
    pub trace: Option<Arc<dyn Fn(&'static str, bool) + Send + Sync>>,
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
struct Roots {
    roots: Arc<PublishRoots>,
    cached: Arc<CachedCommits>,
}

/// What the tenure keeps for the poll loop.
struct Live {
    scanner: Arc<Scanner>,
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
    shared: Arc<RemoteShared>,
    settings: RemoteGcSettings,
    open_floor: OpenFloor,
    confirmed_at: Duration,
    poll: Duration,
    hooks: HalfHooks,
    voldir: std::path::PathBuf,
    reapers: Arc<Mutex<Vec<Arc<Reaper>>>>,
    /// The reaper's stop is registered (once per tenure, before the first
    /// reaper starts).
    reaper_stop: std::sync::atomic::AtomicBool,
    warmer: Arc<Mutex<Option<Warmer>>>,
    cancel: Arc<Cancel>,
}

impl Ctx {
    fn trace(&self, step: &'static str) {
        #[cfg(feature = "testsupport")]
        if let Some(t) = &self.hooks.trace {
            t(step, self.half.is_armed());
        }
        #[cfg(not(feature = "testsupport"))]
        let _ = (step, &self.hooks);
    }

    fn check(&self) -> Result<(), Stop> {
        if self.cancel.is_stopped() {
            Err(Stop::Cancelled)
        } else {
            Ok(())
        }
    }
}

// ------------------------------------------------------------------- steps

fn seed_pass_floor(c: &Ctx) -> Result<PassFloor, Stop> {
    c.check()?;
    lunix_sync::reap::passfloor::seed(&c.data, &c.store).map_err(failed("passfloor"))?;
    c.trace("passfloor");
    Ok(PassFloor(()))
}

fn warm(c: &Ctx, _: &PassFloor) -> Result<WarmDone, Stop> {
    c.check()?;
    if c.index.mode() == IndexMode::Complete {
        c.trace("warm");
        return Ok(WarmDone(()));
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
    *lock(&c.warmer) = Some(w);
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
    loop {
        if c.cancel.sleep(Duration::from_millis(5)) {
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
    c.tier
        .rebuild_inventory_now()
        .map_err(failed("inventory"))?;
    c.trace("inventory");
    Ok(Inventory(()))
}

fn scan(c: &Ctx, _: &Inventory) -> Result<(Scanned, Arc<Scanner>), Stop> {
    c.check()?;
    let scanner = Arc::new(Scanner::new(
        Arc::new(BucketReader::new(c.data.clone())),
        Arc::clone(&c.clock),
    ));
    scanner.run().map_err(failed("scan"))?;
    stamp(c);
    c.trace("scan");
    Ok((Scanned(()), scanner))
}

fn stamp(c: &Ctx) {
    if let Err(e) = ScanStamp::new(&c.voldir).store(c.clock.now()) {
        tracing::warn!(error = %e, volume = %c.name, "the scan stamp was not written: the next attach scans again");
    }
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
    let read = roots.read().map_err(failed("roots"))?;
    let window = read.window.ok_or(Stop::Failed(
        "roots",
        Error::Refused {
            why: "the authority has no window yet",
        },
    ))?;
    for seq in &window.fulls {
        c.check()?;
        cached.warm(*seq).map_err(failed("warm-up"))?;
    }
    if let Some(listed) = scanner.view().commits {
        for seq in listed.keys() {
            c.check()?;
            cached.warm(*seq).map_err(failed("warm-up"))?;
        }
    }
    c.trace("warmup");
    Ok(Roots { roots, cached })
}

/// Step 6: the reaper and the half over the confirmed claim.
fn build_set(c: &Ctx, scanner: &Arc<Scanner>, r: Roots) -> Result<RemoteSet, Stop> {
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
        r.cached.clone() as Arc<dyn BucketCommits>,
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
            pins: r.roots,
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
    let registered = c.shared.add_pre_release_step(
        StopStage::Reaper,
        Box::new(move |left| stop_reaper(&list, &half, left)),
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

/// The reaper's stop (design 3.2 step 4): no admit reaches the half (the gate
/// is closed and no admit is inside), every key is settled, and the half and
/// the reaper are dropped (their workers joined) within `left`. Idle only when
/// each part proved it: a DELETE on the wire that did not end is `NotIdle`, and
/// so is a half another thread still held when the bound ended (the drop proof
/// of `Retired::drop_proven`), and then nothing is released.
///
/// The results of the reaper are not handed to the collector here: nothing
/// steps it between this stop and its close, so a result a stop leaves undrained
/// is lost with the switch. That is the safe direction: the object stays in the
/// condemned list, and the next tenure settles it (a 404 of the segment clears
/// the entry and its mark; a pack or a run that is no longer listed is dropped
/// from the list for the next scan).
fn stop_reaper(list: &Mutex<Vec<Arc<Reaper>>>, half: &SwitchHalf, left: Duration) -> StepEnd {
    // Real time: the waits below are on threads and condvars, not on the
    // volume's clock (which a test moves by hand).
    let started = Instant::now();
    let rest = || left.saturating_sub(started.elapsed());
    half.close_admits();
    let reapers: Vec<Arc<Reaper>> = lock(list).clone();
    for r in &reapers {
        if !r.wait_idle(rest()) {
            tracing::warn!(
                pending = r.pending(),
                "a bucket DELETE did not end within the stop's bound: no release"
            );
            return StepEnd::NotIdle;
        }
    }
    drop(reapers);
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

/// The tenure: steps 1 to 7, in order.
fn tenure(c: &Ctx) -> Result<Live, Stop> {
    let floor = seed_pass_floor(c)?;
    let warmed = warm(c, &floor)?;
    let inv = inventory(c, &warmed)?;
    let (scanned, scanner) = scan(c, &inv)?;
    let r = roots(c, &scanned, &scanner)?;
    let set = build_set(c, &scanner, r)?;
    c.check()?;
    c.trace("arm");
    c.half
        .arm(set)
        .map_err(|e| Stop::Failed("arm", Error::Io(std::io::Error::other(e.to_string()))))?;
    tracing::info!(volume = %c.name, "the remote half is armed");
    Ok(Live { scanner })
}

/// A rebuild after a worker died: steps 5 and 6 again, then the offer; the
/// collector's next `ports` call swaps. The old half's admits close first and its reaper
/// must be idle and settled, so no result is lost at the swap (RC15).
fn rebuild(c: &Ctx, live: &Live) -> Result<(), Stop> {
    c.half.close_admits();
    let old: Vec<Arc<Reaper>> = lock(&c.reapers).clone();
    for r in &old {
        if !r.wait_idle(c.shared.settings().stop_bound) {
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
    let set = build_set(c, &live.scanner, r)?;
    match c.half.offer(set) {
        Ok(replaced) => drop(replaced),
        Err(e) => {
            return Err(Stop::Failed(
                "rebuild",
                Error::Io(std::io::Error::other(e.to_string())),
            ))
        }
    }
    Ok(())
}

/// True when a worker of the armed half is gone.
fn half_closed(c: &Ctx) -> bool {
    #[cfg(feature = "testsupport")]
    if let Some(f) = &c.hooks.rebuild {
        if f.swap(false, Ordering::SeqCst) {
            return true;
        }
    }
    c.half.kinds_closed() || lock(&c.reapers).iter().any(|r| r.is_closed())
}

fn run(c: &Ctx) {
    // Tried again after a pause until it stands or the driver is stopped.
    let live = loop {
        match tenure(c) {
            Ok(l) => break l,
            Err(Stop::Cancelled) => return,
            Err(Stop::Failed(step, e)) => {
                tracing::warn!(volume = %c.name, step, error = %e, "the remote half did not come up; it stays unarmed and tries again");
                if c.cancel.sleep(c.poll) {
                    return;
                }
            }
        }
    };
    let mut failures = 0u32;
    let mut scan_failing = false;
    loop {
        if c.cancel.sleep(Duration::from_secs(1)) {
            return;
        }
        let retired = c.half.take_retired();
        if !retired.is_empty() {
            // A swap happened: the reapers before the newest went with their
            // halves. Dropped here, off every mutex (a drop joins the worker).
            let old: Vec<Arc<Reaper>> = {
                let mut list = lock(&c.reapers);
                let keep = list.len().saturating_sub(1);
                list.drain(..keep).collect()
            };
            drop(retired);
            drop(old);
        }
        match ScanStamp::new(&c.voldir).due(c.clock.now(), c.settings.scan) {
            Ok(true) => match live.scanner.run() {
                Ok(_) => {
                    scan_failing = false;
                    stamp(c);
                }
                Err(e) => {
                    if !std::mem::replace(&mut scan_failing, true) {
                        tracing::warn!(volume = %c.name, error = %e, "the periodic scan failed; tried again each second until it succeeds");
                    }
                }
            },
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(volume = %c.name, error = %e, "the scan stamp cannot be read");
            }
        }
        if failures < 2 && !c.half.offer_pending() && half_closed(c) {
            tracing::error!(volume = %c.name, "a worker of the remote half is gone: the half is rebuilt");
            match rebuild(c, &live) {
                Ok(()) => failures = 0,
                Err(Stop::Cancelled) => return,
                Err(Stop::Failed(step, e)) => {
                    failures += 1;
                    tracing::error!(volume = %c.name, step, error = %e, failures, "the rebuild of the remote half failed");
                }
            }
        }
    }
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
}

/// The first id this engine instance could allocate: one past the highest id
/// any local FULL names (the by-hand order of the hard gate). Read before the
/// device starts, so before the first allocation of the process.
fn open_floor(stack: &VolumeStack) -> Result<OpenFloor, StackError> {
    let codec: Arc<dyn CommitCodec> = stack.crypto.meta().clone();
    let mut high = 0u64;
    for info in CommitStore::list(&stack.store)? {
        let bytes = CommitStore::get(&stack.store, info.seq)?;
        if let Commit::Full(f) = codec.open_commit(info.seq, &bytes)? {
            let named = f
                .new_segments
                .iter()
                .map(|s| s.raw())
                .chain(f.map_packs.iter().map(|p| p.raw()))
                .chain(f.index_packs.iter().map(|r| r.raw()))
                .chain(f.map_root.pack.iter().map(|p| p.raw()));
            for raw in named {
                high = high.max(raw);
            }
        }
    }
    let first = ObjId::from_raw(high.saturating_add(1))
        .map_err(|_| invalid("the highest object id leaves no room for a first id"))?;
    Ok(OpenFloor::new(first))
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
        shared: Arc::clone(&shared),
        settings: s.settings,
        open_floor: floor,
        confirmed_at,
        poll: s.poll,
        hooks: s.hooks,
        voldir: stack.voldir.clone(),
        reapers: shared.reaper_list(),
        reaper_stop: std::sync::atomic::AtomicBool::new(false),
        warmer: Arc::new(Mutex::new(None)),
        cancel: Arc::clone(&cancel),
    });
    let thread_ctx = Arc::clone(&ctx);
    let handle: JoinHandle<()> = std::thread::Builder::new()
        .name(format!("lunixd-remote-{name}"))
        .spawn(move || run(&thread_ctx))
        .map_err(|e| invalid(format!("the remote driver did not start: {e}")))?;
    // Registered in the call that started it. The driver goes first at the
    // stop, so nothing new is armed behind the other stops.
    let handle = Arc::new(Mutex::new(Some(handle)));
    let (stop_cancel, stop_handle) = (Arc::clone(&cancel), Arc::clone(&handle));
    let registered = shared.add_pre_release_step(
        StopStage::Driver,
        Box::new(move |left| {
            stop_cancel.stop();
            let taken = lock(&stop_handle).take();
            let Some(h) = taken else {
                return StepEnd::Idle;
            };
            let ended = bounded_join("remote-driver", left, move || {
                if h.join().is_err() {
                    tracing::error!("the remote driver panicked");
                }
            });
            if ended {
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
