//! The block device in front of an engine (plan M12a steps 5-7; DESIGN §3).
//!
//! [`Device::Ublk`] is the real `lunix-ublk` device. [`Device::Null`] serves
//! nothing: its queue handlers are built (so the journal lanes open and the
//! stale-tail wipe happens, as with a real device) on one thread that keeps
//! them until the device goes away. It exists for the control-plane tests
//! that run without root (`device = "none"` in the config). Marker files in
//! the volume directory stand in for kernel behaviour: `null-device-busy`
//! (detach answers `Busy`, as for a mounted file system),
//! `null-device-quiesce-fails` and `null-device-quiesce-ms` (see
//! `NullDevice::quiesce`).
//!
//! # ublk rules kept here (W1, W1a, W2)
//!
//! * No stop command is ever sent: detach is `UblkDevice::detach`
//!   (`TRY_STOP_DEV`, drain, final commit, `DEL_DEV` of a stopped device),
//!   upgrade and `SIGTERM` are `UblkDevice::quiesce` and then the process
//!   exits.
//! * `delete_by_id` is called only on a device that is DEAD (never started,
//!   M10 re-review R4) and carries this volume's tag: never on a LIVE one.
//! * Queue handlers are dropped only after a drain (the layer's own; for the
//!   null device nothing is ever in flight).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lunix_format::local::DeviceRecord;
use lunix_iface::block::{BlockEngine, QueueConfig, QueueId};
use lunix_iface::store::VolumeDir;
use lunix_store::LocalVolume;
use lunix_ublk::config::Timeouts;
use lunix_ublk::ctl::STATE_DEAD;
use lunix_ublk::{
    current_boot_id, volume_tag, ControlPlane, DeviceLifecycle, IdentityMismatch, Persist,
    RingControl, UblkConfig, UblkDevice, UblkError,
};

/// How to build a device.
#[derive(Clone, Debug)]
pub struct DeviceParams {
    /// Queues (equal to the engine's journal lanes).
    pub queues: u16,
    /// Queue depth.
    pub depth: u16,
    /// `max_io_buf_bytes`.
    pub max_io_buf_bytes: u32,
    /// The volume chunk size (`io_opt`).
    pub chunk_bytes: u32,
    /// Queue thread CPUs.
    pub cpus: Vec<usize>,
    /// Watchdogs.
    pub timeouts: Timeouts,
}

/// Why a device operation failed.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    /// The device has openers (mounted, open, udev probe): nothing changed.
    #[error("the device is busy (mounted or open); nothing changed")]
    Busy,
    /// The ublk layer failed.
    #[error(transparent)]
    Ublk(#[from] UblkError),
    /// The engine failed.
    #[error("engine: {0}")]
    Engine(#[from] lunix_iface::Error),
    /// The null device's thread failed.
    #[error("{0}")]
    Other(String),
}

/// A device serving one engine.
pub enum Device {
    /// A real ublk device.
    Ublk(UblkDevice),
    /// No block device (tests without root).
    Null(NullDevice),
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ublk(d) => f.debug_tuple("Ublk").field(&d.dev_id()).finish(),
            Self::Null(_) => f.write_str("Null"),
        }
    }
}

/// What starting a device did.
pub struct Started {
    /// The device.
    pub device: Device,
    /// An existing device was recovered.
    pub recovered: bool,
}

impl Device {
    /// Bytes the device's queues hold locked (tag buffers and thread stacks;
    /// 0 for the null device).
    pub fn locked_bytes(&self) -> u64 {
        match self {
            Self::Ublk(d) => d.locked_bytes(),
            Self::Null(_) => 0,
        }
    }

    /// The ublk id (`None` for the null device).
    pub fn dev_id(&self) -> Option<u32> {
        match self {
            Self::Ublk(d) => Some(d.dev_id()),
            Self::Null(_) => None,
        }
    }

    /// `/dev/ublkbN`.
    pub fn bdev_path(&self) -> Option<String> {
        match self {
            Self::Ublk(d) => Some(d.bdev_path()),
            Self::Null(_) => None,
        }
    }

    /// Queues and depth in use.
    pub fn geometry(&self) -> (u16, u16) {
        match self {
            Self::Ublk(d) => {
                let i = d.info();
                (i.nr_hw_queues, i.queue_depth)
            }
            Self::Null(n) => (n.queues, n.depth),
        }
    }

    /// False when the device holds no started request: the layer's lifecycle
    /// is stopping (a detach got past `TRY_STOP_DEV`) or deleted. Taken from
    /// the layer, never from an error kind (M12a re-review R3).
    pub fn needs_quiesce(&self) -> bool {
        match self {
            Self::Ublk(d) => !matches!(
                d.lifecycle(),
                DeviceLifecycle::Stopping | DeviceLifecycle::Deleted
            ),
            Self::Null(_) => true,
        }
    }

    /// Non-fatal problems of the attach.
    pub fn warnings(&self) -> Vec<String> {
        match self {
            Self::Ublk(d) => d.warnings(),
            Self::Null(_) => Vec::new(),
        }
    }

    /// Detach: `TRY_STOP_DEV` (retried while `Busy` for at most
    /// `busy_retry`, for udev's probe of a new device), drain, the engine's
    /// final commit, `DEL_DEV`. `Busy` changes nothing.
    ///
    /// # Errors
    /// [`DeviceError::Busy`], or the layer's error (the engine's final commit
    /// failing still deletes the device).
    pub fn detach(&self, busy_retry: Duration) -> Result<(), DeviceError> {
        self.detach_after_stop(busy_retry, &|| {})
    }

    /// [`Device::detach`] with `after_stop` run once the stop got through
    /// (`TRY_STOP_DEV` succeeded, or the null device's busy marker is absent)
    /// and before the engine's final commit. The backend flow sets its mode
    /// cell there: **never before**, so a detach that answered `Busy` leaves
    /// the cell at `Quiesce` (design 3.5, S2). It runs again for a device that
    /// is already stopping (a retried call whose first drain failed), so the
    /// retry's own mode and watchdog replace the first call's (review 55 S1).
    ///
    /// # Errors
    /// As [`Device::detach`].
    pub fn detach_after_stop(
        &self,
        busy_retry: Duration,
        after_stop: &dyn Fn(),
    ) -> Result<(), DeviceError> {
        match self {
            Self::Ublk(d) => {
                stop_through(
                    d.lifecycle(),
                    busy_retry,
                    || d.try_stop(),
                    after_stop,
                    &|| std::thread::sleep(Duration::from_millis(200)),
                )?;
                // The device is `Stopping` now: `detach` skips the stop.
                Ok(d.detach()?)
            }
            Self::Null(n) => n.detach(after_stop),
        }
    }

    /// Grows the device and the engine; the caller persists the record.
    ///
    /// # Errors
    /// The layer's or the engine's error.
    pub fn grow(&self, bytes: u64) -> Result<(), DeviceError> {
        match self {
            Self::Ublk(d) => Ok(d.grow(bytes)?),
            Self::Null(n) => Ok(n.engine.grow(bytes)?),
        }
    }

    /// The record to persist after a grow (`None` for the null device).
    pub fn record(&self) -> Option<DeviceRecord> {
        match self {
            Self::Ublk(d) => Some(d.record()),
            Self::Null(_) => None,
        }
    }

    /// `QUIESCE_DEV`, a true drain, then the engine's final commit. After
    /// `Ok` the process must exit without touching the device again (W1).
    /// The inner value is the final commit's failure, if any (the next start
    /// recovers from the journal).
    ///
    /// # Errors
    /// A quiesce or drain timeout (the device is latched quiescing; the
    /// daemon keeps running and logs) or a command error.
    pub fn quiesce(&self, timeout: Duration) -> Result<Option<String>, DeviceError> {
        match self {
            Self::Ublk(d) => {
                let q = d.quiesce(timeout)?;
                Ok(q.engine_error().map(ToString::to_string))
            }
            Self::Null(n) => n.quiesce(),
        }
    }
}

/// The stop phase of a ublk detach: `TRY_STOP_DEV` while the device serves
/// (retried while `Busy` for at most `busy_retry`), then `after_stop`. A device
/// that is already `Stopping` (an earlier call got through the stop and failed
/// later, e.g. a drain timeout) runs `after_stop` again without a second stop:
/// the retry's mode cell and watchdog must replace the first call's. Any other
/// lifecycle runs neither (the layer answers it).
fn stop_through(
    life: DeviceLifecycle,
    busy_retry: Duration,
    mut try_stop: impl FnMut() -> Result<(), UblkError>,
    after_stop: &dyn Fn(),
    pause: &dyn Fn(),
) -> Result<(), DeviceError> {
    match life {
        DeviceLifecycle::Serving => {
            let start = Instant::now();
            loop {
                match try_stop() {
                    Ok(()) => break,
                    Err(UblkError::Busy { .. }) => {
                        if start.elapsed() >= busy_retry {
                            return Err(DeviceError::Busy);
                        }
                        pause();
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            after_stop();
        }
        DeviceLifecycle::Stopping => after_stop(),
        DeviceLifecycle::Quiescing | DeviceLifecycle::Deleted => {}
    }
    Ok(())
}

/// The device of `device = "none"`: queue handlers on one parked thread.
pub struct NullDevice {
    engine: Arc<dyn BlockEngine>,
    /// `timeouts.engine`: the watchdog of the engine's final commit, as the
    /// ublk layer has it.
    engine_timeout: Duration,
    voldir: PathBuf,
    queues: u16,
    depth: u16,
    stop: Mutex<Option<mpsc::Sender<()>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// The stop got through (as a ublk device's `Stopping`): a retried detach
    /// skips the busy check and the thread join.
    stopping: AtomicBool,
}

impl NullDevice {
    /// Builds every queue handler on a new thread and keeps them there.
    ///
    /// # Errors
    /// A handler that could not be built (bad lane count, journal error).
    pub fn start(
        engine: Arc<dyn BlockEngine>,
        voldir: &Path,
        p: &DeviceParams,
    ) -> Result<Self, DeviceError> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let e = Arc::clone(&engine);
        let (queues, depth, buf) = (p.queues, p.depth, p.max_io_buf_bytes);
        let thread = std::thread::Builder::new()
            .name("lunix-nulldev".into())
            .spawn(move || {
                let mut handlers = Vec::new();
                for q in 0..queues {
                    let cfg = QueueConfig {
                        queue: QueueId(q),
                        nr_queues: queues,
                        depth,
                        max_io_buf_bytes: buf,
                    };
                    match e.queue_handler(&cfg) {
                        Ok(h) => handlers.push(h),
                        Err(err) => {
                            let _ = ready_tx.send(Err(err.to_string()));
                            return;
                        }
                    }
                }
                let _ = ready_tx.send(Ok(()));
                // Nothing is ever in flight: dropping after the stop is a drain.
                let _ = stop_rx.recv();
                drop(handlers);
            })
            .map_err(|e| DeviceError::Other(e.to_string()))?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(DeviceError::Other(e));
            }
            Err(_) => {
                let _ = thread.join();
                return Err(DeviceError::Other("null device thread died".into()));
            }
        }
        Ok(Self {
            engine,
            engine_timeout: p.timeouts.engine,
            voldir: voldir.to_path_buf(),
            queues,
            depth,
            stop: Mutex::new(Some(stop_tx)),
            thread: Mutex::new(Some(thread)),
            stopping: AtomicBool::new(false),
        })
    }

    /// Test hooks of the shutdown tests: `null-device-quiesce-fails` makes the
    /// quiesce fail as a `QUIESCE_DEV` timeout would (the device is then
    /// latched quiescing, like a real one), `null-device-quiesce-ms` (a
    /// number) makes it take that long.
    fn quiesce(&self) -> Result<Option<String>, DeviceError> {
        if let Ok(t) = std::fs::read_to_string(self.voldir.join("null-device-quiesce-ms")) {
            if let Ok(ms) = t.trim().parse::<u64>() {
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
        if self.voldir.join("null-device-quiesce-fails").exists() {
            return Err(DeviceError::Ublk(UblkError::QuiesceTimeout));
        }
        Ok(self.engine_quiesce()?.map(|e| e.to_string()))
    }

    /// The engine's final commit under the watchdog of `timeouts.engine`, as
    /// `UblkDevice` runs it: on expiry the helper thread is left running and
    /// the caller gets `UblkError::Timeout`.
    fn engine_quiesce(&self) -> Result<Option<lunix_iface::Error>, DeviceError> {
        let (tx, rx) = mpsc::sync_channel(1);
        let e = Arc::clone(&self.engine);
        std::thread::Builder::new()
            .name("null-engine-quiesce".into())
            .spawn(move || answer_after_drop(e, &tx))
            .map_err(|e| DeviceError::Other(e.to_string()))?;
        match self.await_engine(&rx) {
            Ok(r) => Ok(r.err()),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(DeviceError::Ublk(UblkError::Timeout {
                op: "engine quiesce",
                after: self.engine_timeout,
            })),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(DeviceError::Other("the engine quiesce thread died".into()))
            }
        }
    }

    /// The watchdog's wait for the helper's answer.
    #[cfg(not(any(test, feature = "testsupport")))]
    fn await_engine(
        &self,
        rx: &mpsc::Receiver<lunix_iface::Result<()>>,
    ) -> Result<lunix_iface::Result<()>, mpsc::RecvTimeoutError> {
        rx.recv_timeout(self.engine_timeout)
    }

    /// The watchdog's wait, with the test hook `null-device-engine-timeouts`:
    /// a file in the volume directory holding a number N makes the next N
    /// waits end as a watchdog timeout (the file counts down and goes at 0),
    /// at the moment the test chooses instead of after `engine_timeout` of
    /// wall time. A wait that got its answer first still reports the timeout.
    #[cfg(any(test, feature = "testsupport"))]
    fn await_engine(
        &self,
        rx: &mpsc::Receiver<lunix_iface::Result<()>>,
    ) -> Result<lunix_iface::Result<()>, mpsc::RecvTimeoutError> {
        const SLICE: Duration = Duration::from_millis(10);
        let end = Instant::now() + self.engine_timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left.min(SLICE)) {
                Ok(r) => {
                    return if self.take_forced_timeout() {
                        Err(mpsc::RecvTimeoutError::Timeout)
                    } else {
                        Ok(r)
                    };
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if left <= SLICE || self.take_forced_timeout() {
                        return Err(mpsc::RecvTimeoutError::Timeout);
                    }
                }
                Err(e @ mpsc::RecvTimeoutError::Disconnected) => return Err(e),
            }
        }
    }

    /// One count of `null-device-engine-timeouts`, if the hook is set.
    #[cfg(any(test, feature = "testsupport"))]
    fn take_forced_timeout(&self) -> bool {
        let path = self.voldir.join("null-device-engine-timeouts");
        let Some(n) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| t.trim().parse::<u32>().ok())
            .filter(|n| *n > 0)
        else {
            return false;
        };
        let updated = if n == 1 {
            std::fs::remove_file(&path)
        } else {
            std::fs::write(&path, (n - 1).to_string())
        };
        updated.is_ok()
    }

    /// Test hook of the retried-detach tests (compiled for tests only):
    /// `null-device-drain-fails-once` makes the first detach fail after the
    /// stop, as a ublk drain timeout does (the marker is removed; the device
    /// stays stopping).
    fn detach(&self, after_stop: &dyn Fn()) -> Result<(), DeviceError> {
        if !self.stopping.load(Ordering::SeqCst) && self.voldir.join("null-device-busy").exists() {
            return Err(DeviceError::Busy);
        }
        self.stopping.store(true, Ordering::SeqCst);
        after_stop();
        if let Some(tx) = crate::lock(&self.stop).take() {
            let _ = tx.send(());
        }
        if let Some(t) = crate::lock(&self.thread).take() {
            let _ = t.join();
        }
        #[cfg(any(test, feature = "testsupport"))]
        {
            let marker = self.voldir.join("null-device-drain-fails-once");
            if marker.exists() {
                std::fs::remove_file(&marker).map_err(|e| DeviceError::Other(e.to_string()))?;
                return Err(DeviceError::Ublk(UblkError::DrainTimeout {
                    after: self.engine_timeout,
                }));
            }
        }
        match self.engine_quiesce()? {
            None => Ok(()),
            Some(e) => Err(e.into()),
        }
    }
}

/// The helper thread's end: the engine's quiesce, then the engine handle is
/// dropped **before** the answer is sent, so the caller that wakes on the
/// answer cannot find a clone of the engine (and through it the volume's
/// `LOCK`) still held by this thread (review 55 S4). The receiver is gone
/// after a watchdog timeout; the value is then dropped.
fn answer_after_drop(e: Arc<dyn BlockEngine>, tx: &mpsc::SyncSender<lunix_iface::Result<()>>) {
    let r = e.quiesce();
    drop(e);
    let _ = tx.send(r);
}

impl Drop for NullDevice {
    fn drop(&mut self) {
        if let Some(tx) = crate::lock(&self.stop).take() {
            let _ = tx.send(());
        }
        if let Some(t) = crate::lock(&self.thread).take() {
            let _ = t.join();
        }
    }
}

fn ublk_config(store: &LocalVolume, p: &DeviceParams) -> UblkConfig {
    let mut cfg = UblkConfig::new(store.uuid());
    cfg.queues = p.queues;
    cfg.depth = p.depth;
    cfg.max_io_buf_bytes = p.max_io_buf_bytes;
    cfg.chunk_bytes = p.chunk_bytes;
    cfg.cpus.clone_from(&p.cpus);
    cfg.timeouts = p.timeouts;
    cfg
}

/// M10 re-review R4: a crash between persisting `state/device` and
/// `START_DEV` leaves a DEAD device with this volume's tag that nothing
/// deletes. Delete it, but only after re-reading it: DEAD (never LIVE, so the
/// delete is not a stop, W1a) and carrying this volume's tag.
fn delete_dead_own_device(rec: &DeviceRecord, timeouts: Timeouts) {
    let ctl = RingControl::new(timeouts);
    let info = match ctl.dev_info(rec.dev_id) {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(dev_id = rec.dev_id, error = %e, "cannot read the dead device; left alone");
            return;
        }
    };
    if info.state != STATE_DEAD {
        return;
    }
    if info.ublksrv_flags != volume_tag(&rec.volume_uuid) {
        tracing::warn!(
            dev_id = rec.dev_id,
            "dead device carries another tag; left alone"
        );
        return;
    }
    match UblkDevice::delete_by_id(rec.dev_id, timeouts, false) {
        Ok(()) => tracing::info!(
            dev_id = rec.dev_id,
            "deleted this volume's never-started (dead) device"
        ),
        Err(e) => {
            tracing::warn!(dev_id = rec.dev_id, error = %e, "could not delete this volume's dead device; it stays until reboot")
        }
    }
}

/// Starts the ublk device of `engine`: recovers the device `state/device`
/// names when it passes the identity checks (same boot, QUIESCED or LIVE
/// without a server, same geometry and tag), else adds a new one with the
/// record written between `SET_PARAMS` and `START_DEV`.
///
/// # Errors
/// The layer's error. `UblkError::Busy` (a live server still runs) is passed
/// on; an identity refusal falls back to a new device.
pub fn start_ublk(
    engine: Arc<dyn BlockEngine>,
    store: &LocalVolume,
    p: &DeviceParams,
) -> Result<Started, DeviceError> {
    let cfg = ublk_config(store, p);
    let dyn_engine = engine;
    if let Some(rec) = store.device_record()? {
        let same_boot = current_boot_id().is_ok_and(|b| b == rec.boot_id);
        if rec.volume_uuid == store.uuid() && same_boot {
            match UblkDevice::recover(Arc::clone(&dyn_engine), cfg.clone(), &rec) {
                Ok(d) => {
                    return Ok(Started {
                        device: Device::Ublk(d),
                        recovered: true,
                    })
                }
                Err(UblkError::Identity { dev_id, why }) => {
                    tracing::warn!(dev_id, why = %why, "recorded device not recovered; adding a new one");
                    if matches!(why, IdentityMismatch::State { state } if state == STATE_DEAD) {
                        delete_dead_own_device(&rec, p.timeouts);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            tracing::info!(
                dev_id = rec.dev_id,
                "device record from another boot or volume; adding a new device"
            );
        }
    }
    let s = store.clone();
    let persist: Persist = Box::new(move |rec: &DeviceRecord| {
        s.store_device_record(rec)
            .map_err(|e| UblkError::Io(std::io::Error::other(e.to_string())))
    });
    let d = UblkDevice::add_persisting(dyn_engine, cfg, persist)?;
    Ok(Started {
        device: Device::Ublk(d),
        recovered: false,
    })
}

/// What the kernel holds for a device record of this boot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RecordedDevice {
    /// QUIESCED or LIVE with this volume's tag: recover it.
    Recoverable,
    /// DEAD with this volume's tag (never started, or stopped and not deleted).
    DeadOwn,
    /// No such device, or another volume's: the record is stale (a detach
    /// completed, or the id was reused).
    Gone,
    /// The kernel could not be asked (no `ublk_drv`, an error): leave it.
    Unknown,
}

/// Looks at the device `rec` names (read-only, `GET_DEV_INFO`).
pub fn probe_recorded(rec: &DeviceRecord) -> RecordedDevice {
    let ctl = RingControl::new(Timeouts::default());
    match ctl.dev_info(rec.dev_id) {
        Ok(i) if i.ublksrv_flags != volume_tag(&rec.volume_uuid) => RecordedDevice::Gone,
        Ok(i) if i.state == STATE_DEAD => RecordedDevice::DeadOwn,
        Ok(i)
            if i.state == lunix_ublk::ctl::STATE_QUIESCED
                || i.state == lunix_ublk::ctl::STATE_LIVE =>
        {
            RecordedDevice::Recoverable
        }
        Ok(_) => RecordedDevice::Unknown,
        Err(UblkError::Ctl { errno, .. }) if errno.0 == libc::ENOENT || errno.0 == libc::ENODEV => {
            RecordedDevice::Gone
        }
        Err(_) => RecordedDevice::Unknown,
    }
}

/// Deletes this volume's DEAD device of `rec` (re-checked inside).
pub fn delete_dead(rec: &DeviceRecord) {
    delete_dead_own_device(rec, Timeouts::default());
}

/// True when the kernel has a device with this id (for the tombstone of a
/// device left after a failed start).
pub fn kernel_has_device(dev_id: u32) -> bool {
    !matches!(
        RingControl::new(Timeouts::default()).dev_info(dev_id),
        Err(UblkError::Ctl { errno, .. }) if errno.0 == libc::ENOENT || errno.0 == libc::ENODEV
    )
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::atomic::AtomicUsize;

    use lunix_iface::block::{QueueHandler, ResizeHook};
    use lunix_iface::stats::EngineStats;

    use super::*;

    fn run(life: DeviceLifecycle) -> (Result<(), DeviceError>, usize, usize) {
        let (stops, marks) = (Cell::new(0usize), Cell::new(0usize));
        let r = stop_through(
            life,
            Duration::ZERO,
            || {
                stops.set(stops.get() + 1);
                Ok(())
            },
            &|| marks.set(marks.get() + 1),
            &|| {},
        );
        (r, stops.get(), marks.get())
    }

    /// Review 55 S1: a device already `Stopping` (an earlier detach got through
    /// `TRY_STOP_DEV` and failed later) runs `after_stop` again, without a
    /// second stop, so the retry's mode and watchdog are set.
    #[test]
    fn after_stop_runs_for_a_serving_and_for_a_stopping_device() {
        let (r, stops, marks) = run(DeviceLifecycle::Serving);
        assert!(r.is_ok());
        assert_eq!((stops, marks), (1, 1), "serving: one stop, then the mark");
        let (r, stops, marks) = run(DeviceLifecycle::Stopping);
        assert!(r.is_ok());
        assert_eq!((stops, marks), (0, 1), "stopping: no stop, the mark again");
        for life in [DeviceLifecycle::Quiescing, DeviceLifecycle::Deleted] {
            let (r, stops, marks) = run(life);
            assert!(r.is_ok());
            assert_eq!((stops, marks), (0, 0), "{life:?}: nothing here");
        }
    }

    /// A stop that stays `Busy` past the retry window answers `Busy` and
    /// never marks (the mode cell stays `Quiesce`, S2).
    #[test]
    fn a_busy_stop_never_marks() {
        let marks = Cell::new(0usize);
        let r = stop_through(
            DeviceLifecycle::Serving,
            Duration::ZERO,
            || Err(UblkError::Busy { what: "test" }),
            &|| marks.set(marks.get() + 1),
            &|| {},
        );
        assert!(matches!(r, Err(DeviceError::Busy)), "{r:?}");
        assert_eq!(marks.get(), 0);
    }

    /// An engine that notes whether the helper's answer had already been sent
    /// when its last handle was dropped.
    struct Spy {
        rx: Arc<Mutex<mpsc::Receiver<lunix_iface::Result<()>>>>,
        answered_first: Arc<AtomicUsize>,
    }

    impl Drop for Spy {
        fn drop(&mut self) {
            if crate::lock(&self.rx).try_recv().is_ok() {
                self.answered_first.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    impl BlockEngine for Spy {
        fn size_bytes(&self) -> u64 {
            0
        }
        fn queue_handler(&self, _: &QueueConfig) -> lunix_iface::Result<Box<dyn QueueHandler>> {
            Err(lunix_iface::Error::Closed)
        }
        fn grow(&self, _: u64) -> lunix_iface::Result<()> {
            Ok(())
        }
        fn set_on_resize(&self, _: Arc<dyn ResizeHook>) {}
        fn quiesce(&self) -> lunix_iface::Result<()> {
            Ok(())
        }
        fn stats(&self) -> EngineStats {
            EngineStats::default()
        }
    }

    /// Review 55 S4: the null device's helper drops the engine before it
    /// sends the answer; after the answer nothing of the helper holds the
    /// engine or the volume's `LOCK`.
    #[test]
    fn the_helper_drops_the_engine_before_it_answers() {
        let (tx, rx) = mpsc::sync_channel(1);
        let seen = Arc::new(AtomicUsize::new(0));
        let spy = Spy {
            rx: Arc::new(Mutex::new(rx)),
            answered_first: Arc::clone(&seen),
        };
        let rx = Arc::clone(&spy.rx);
        let e: Arc<dyn BlockEngine> = Arc::new(spy);
        answer_after_drop(e, &tx);
        assert_eq!(
            seen.load(Ordering::SeqCst),
            0,
            "the engine was dropped after the answer was sent"
        );
        assert!(crate::lock(&rx).try_recv().is_ok(), "the answer was sent");
    }
}
