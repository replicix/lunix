//! The wrappers a local volume is opened with so that a live backend add can
//! switch it to an attached volume without reopening the engine (S-3).
//!
//! The engine takes its authority, observer, pressure view and pin source as
//! `Arc<dyn ..>` at open. The stack opens **every** local volume with the four
//! wrappers here; they are inert (the local volume's own behaviour) until the
//! flip arms them, and **one way**: each is a `OnceLock`, so a wrapper that
//! could be re-armed, reset or fall back is unrepresentable. A released
//! authority reads `Fenced` through the wrapper (it latches), which is what
//! keeps a detached volume from cutting; nothing here undoes an arm.
//!
//! Arming is idempotent for the same object (N-2): a step that was retried
//! after an error arms again with the same `Arc` and gets `Ok`. A different
//! object is [`SwitchError::AlreadyArmed`].
//!
//! Arming order under the hold: pins, pressure, observer, then the authority
//! last: the engine's `seal` reads `authority.epoch()`, and the write path
//! reads `fence()` first.
//!
//! [`SwitchAuthority::held_open`] is the state of a volume opened `Held` for a
//! resume (S-2): `Claiming` at epoch 0 until armed, so writes park, nothing
//! cuts and local GC stays inert while the slot after the tip is read.
//! No engine path that runs in `Claiming` reads the epoch (the test
//! `held_open_class_a_parks_writes_without_epoch` counts the reads).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use lunix_format::{CommitSeq, Epoch, WriteSeq};
use lunix_iface::space::{NoPressure, SpacePressure};
use lunix_iface::store::{PinRoot, PinSource};
use lunix_iface::sync::{AuthorityState, CommitObserver, CommitPublished, FenceState};
use lunix_iface::Result;

use crate::lease::Authority;
use crate::publish::AdmittedBytes;

/// Why an arm was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
pub enum SwitchError {
    /// Armed with a different object already.
    #[error("the switch is armed with another object; a switch never changes back")]
    AlreadyArmed,
    /// The flip arms the authority last: another wrapper is still unarmed.
    #[error(
        "the authority is armed last: the pins, the pressure and the observer are not all armed"
    )]
    NotLast,
}

/// Hands out the sequence numbers that say in which order the wrappers were
/// armed (the flip arms the authority last; a test reads the order, so a
/// reordering is visible without a race).
static ARMED: AtomicU64 = AtomicU64::new(1);

/// 0 until stamped.
#[derive(Debug, Default)]
struct Stamp(AtomicU64);

impl Stamp {
    fn set_once(&self) {
        let n = ARMED.fetch_add(1, Ordering::SeqCst);
        let _ = self
            .0
            .compare_exchange(0, n, Ordering::SeqCst, Ordering::SeqCst);
    }

    fn get(&self) -> Option<u64> {
        match self.0.load(Ordering::SeqCst) {
            0 => None,
            n => Some(n),
        }
    }
}

fn same<T: ?Sized>(a: &Arc<T>, b: &Arc<T>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The state before the flip.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unarmed {
    /// A volume with no backend: epoch 0, always `Live`.
    Local,
    /// A volume opened held for a resume: epoch 0, `Claiming`.
    HeldOpen,
}

/// The lease state of a volume that may gain a backend.
#[derive(Debug)]
pub struct SwitchAuthority {
    unarmed: Unarmed,
    armed: OnceLock<Authority>,
    stamp: Stamp,
}

impl SwitchAuthority {
    /// A local volume's authority: epoch 0, `Live`, until armed.
    pub fn new() -> Self {
        Self {
            unarmed: Unarmed::Local,
            armed: OnceLock::new(),
            stamp: Stamp::default(),
        }
    }

    /// The authority of a volume opened held for a resume: epoch 0 and
    /// `Claiming` until armed.
    pub fn held_open() -> Self {
        Self {
            unarmed: Unarmed::HeldOpen,
            armed: OnceLock::new(),
            stamp: Stamp::default(),
        }
    }

    /// Forwards everything to `auth` from now on.
    ///
    /// # Errors
    /// [`SwitchError::AlreadyArmed`] when another authority was armed.
    pub fn arm(&self, auth: &Authority) -> Result<(), SwitchError> {
        match self.armed.set(auth.clone()) {
            Ok(()) => self.stamp.set_once(),
            Err(_) if self.is_armed_with(auth) => {}
            Err(_) => return Err(SwitchError::AlreadyArmed),
        }
        Ok(())
    }

    /// The order this wrapper was armed in (see [`SwitchAuthority::arm_last`]);
    /// `None` while unarmed.
    pub fn armed_at(&self) -> Option<u64> {
        self.stamp.get()
    }

    /// The flip's arm: as [`arm`](Self::arm), but refused with
    /// [`SwitchError::NotLast`] unless the pins, the pressure and the observer
    /// are armed already. The fence reads `Claiming` from this moment on, so
    /// everything the parked writes and the claim read must be in place first.
    ///
    /// # Errors
    /// [`SwitchError::NotLast`], and `arm`'s.
    pub fn arm_last(
        &self,
        auth: &Authority,
        pins: &SwitchPins,
        pressure: &SwitchPressure,
        observer: &SwitchObserver,
    ) -> Result<(), SwitchError> {
        if !(pins.is_armed() && pressure.is_armed() && observer.is_armed()) {
            return Err(SwitchError::NotLast);
        }
        self.arm(auth)
    }

    fn is_armed_with(&self, auth: &Authority) -> bool {
        self.armed.get().is_some_and(|a| Arc::ptr_eq(&a.0, &auth.0))
    }

    /// True once armed.
    pub fn is_armed(&self) -> bool {
        self.armed.get().is_some()
    }
}

impl Default for SwitchAuthority {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthorityState for SwitchAuthority {
    fn epoch(&self) -> Epoch {
        self.armed.get().map_or(Epoch(0), AuthorityState::epoch)
    }

    fn fence(&self) -> FenceState {
        match self.armed.get() {
            Some(a) => a.fence(),
            None => match self.unarmed {
                Unarmed::Local => FenceState::Live,
                Unarmed::HeldOpen => FenceState::Claiming,
            },
        }
    }

    fn valid_until(&self) -> Option<Duration> {
        self.armed.get().and_then(AuthorityState::valid_until)
    }

    fn authority_tip(&self) -> Option<CommitSeq> {
        self.armed.get().and_then(AuthorityState::authority_tip)
    }

    fn published_cut_seq(&self) -> Option<WriteSeq> {
        self.armed.get().and_then(AuthorityState::published_cut_seq)
    }
}

/// The commit observer of a volume that may gain a backend: ignores every
/// commit until armed with the publisher's.
#[derive(Default)]
pub struct SwitchObserver {
    armed: OnceLock<Arc<dyn CommitObserver>>,
    stamp: Stamp,
}

impl SwitchObserver {
    /// An unarmed observer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forwards every commit to `observer` from now on.
    ///
    /// # Errors
    /// [`SwitchError::AlreadyArmed`] when another observer was armed.
    pub fn arm(&self, observer: Arc<dyn CommitObserver>) -> Result<(), SwitchError> {
        if let Err(again) = self.armed.set(observer) {
            let same_one = self.armed.get().is_some_and(|a| same(a, &again));
            if !same_one {
                return Err(SwitchError::AlreadyArmed);
            }
        } else {
            self.stamp.set_once();
        }
        Ok(())
    }

    /// The order this wrapper was armed in; `None` while unarmed.
    pub fn armed_at(&self) -> Option<u64> {
        self.stamp.get()
    }

    /// True once armed.
    pub fn is_armed(&self) -> bool {
        self.armed.get().is_some()
    }
}

impl std::fmt::Debug for SwitchObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchObserver")
            .field("armed", &self.is_armed())
            .finish()
    }
}

impl CommitObserver for SwitchObserver {
    fn committed(&self, info: &CommitPublished) {
        if let Some(o) = self.armed.get() {
            o.committed(info);
        }
    }
}

/// The unsynced-bytes view of a volume that may gain a backend: no cap and
/// nothing unsynced until armed with the publisher's.
#[derive(Default)]
pub struct SwitchPressure {
    armed: OnceLock<Arc<dyn SpacePressure>>,
    stamp: Stamp,
}

impl SwitchPressure {
    /// An unarmed view.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reports `pressure` from now on.
    ///
    /// # Errors
    /// [`SwitchError::AlreadyArmed`] when another view was armed.
    pub fn arm(&self, pressure: Arc<dyn SpacePressure>) -> Result<(), SwitchError> {
        if let Err(again) = self.armed.set(pressure) {
            let same_one = self.armed.get().is_some_and(|a| same(a, &again));
            if !same_one {
                return Err(SwitchError::AlreadyArmed);
            }
        } else {
            self.stamp.set_once();
        }
        Ok(())
    }

    /// The order this wrapper was armed in; `None` while unarmed.
    pub fn armed_at(&self) -> Option<u64> {
        self.stamp.get()
    }

    /// True once armed.
    pub fn is_armed(&self) -> bool {
        self.armed.get().is_some()
    }
}

impl std::fmt::Debug for SwitchPressure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchPressure")
            .field("armed", &self.is_armed())
            .finish()
    }
}

impl SpacePressure for SwitchPressure {
    fn unsynced_bytes(&self) -> u64 {
        self.armed
            .get()
            .map_or_else(|| NoPressure.unsynced_bytes(), |p| p.unsynced_bytes())
    }

    fn unsynced_max(&self) -> u64 {
        self.armed
            .get()
            .map_or_else(|| NoPressure.unsynced_max(), |p| p.unsynced_max())
    }

    fn drain_rate(&self) -> Option<u64> {
        self.armed
            .get()
            .map_or_else(|| NoPressure.drain_rate(), |p| p.drain_rate())
    }
}

/// The pin source of a volume that may gain a backend: the local pins, the
/// copy's holds while they exist, and the publisher's `Unpublished` roots once
/// armed. A pin source that cannot be read is an error, never skipped (GC must
/// not run past a pin it cannot read).
pub struct SwitchPins {
    local: Arc<dyn PinSource>,
    holds: Mutex<Option<Arc<dyn PinSource>>>,
    armed: OnceLock<Arc<dyn PinSource>>,
    stamp: Stamp,
}

impl SwitchPins {
    /// Pins of a local volume: `local` alone until the add installs its holds
    /// and the flip arms the publisher's.
    pub fn new(local: Arc<dyn PinSource>) -> Self {
        Self {
            local,
            holds: Mutex::new(None),
            armed: OnceLock::new(),
            stamp: Stamp::default(),
        }
    }

    /// Installs the copy's holds (the open of a volume with an add in
    /// progress does it before the first GC pass and index merge).
    pub fn set_holds(&self, holds: Arc<dyn PinSource>) {
        *lock(&self.holds) = Some(holds);
    }

    /// Drops the copy's holds (the add finished or aborted).
    pub fn drop_holds(&self) {
        *lock(&self.holds) = None;
    }

    /// True while the copy's holds are installed.
    pub fn has_holds(&self) -> bool {
        lock(&self.holds).is_some()
    }

    /// Adds the publisher's pins from now on.
    ///
    /// # Errors
    /// [`SwitchError::AlreadyArmed`] when another source was armed.
    pub fn arm(&self, publisher: Arc<dyn PinSource>) -> Result<(), SwitchError> {
        if let Err(again) = self.armed.set(publisher) {
            let same_one = self.armed.get().is_some_and(|a| same(a, &again));
            if !same_one {
                return Err(SwitchError::AlreadyArmed);
            }
        } else {
            self.stamp.set_once();
        }
        Ok(())
    }

    /// The order this wrapper was armed in; `None` while unarmed.
    pub fn armed_at(&self) -> Option<u64> {
        self.stamp.get()
    }

    /// True once armed.
    pub fn is_armed(&self) -> bool {
        self.armed.get().is_some()
    }
}

impl std::fmt::Debug for SwitchPins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwitchPins")
            .field("holds", &self.has_holds())
            .field("armed", &self.is_armed())
            .finish_non_exhaustive()
    }
}

impl PinSource for SwitchPins {
    fn roots(&self) -> Result<Vec<PinRoot>> {
        let mut out = self.local.roots()?;
        // Copy the handle out: the guard is not held across the call.
        let holds = lock(&self.holds).clone();
        if let Some(h) = holds {
            out.extend(h.roots()?);
        }
        if let Some(p) = self.armed.get() {
            out.extend(p.roots()?);
        }
        Ok(out)
    }

    /// The holds' own answer while they are installed: dropped holds pin
    /// nothing, so nothing is kept for them.
    fn add_generation(&self) -> Option<u64> {
        // Copy the handle out: the guard is not held across the call.
        let holds = lock(&self.holds).clone();
        holds.and_then(|h| h.add_generation())
    }
}

/// The engine's admission counter as the publisher's [`AdmittedBytes`].
///
/// The publisher is opened before the engine can hand out its view (the
/// engine reads the publisher's pressure at open), so the view is bound once,
/// late; until then the figure reads 0.
#[derive(Default)]
pub struct EngineAdmitted {
    view: OnceLock<Arc<dyn Fn() -> u64 + Send + Sync>>,
}

impl EngineAdmitted {
    /// An unbound counter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Binds `Engine::admitted_view()`. The first binding wins.
    ///
    /// # Errors
    /// [`SwitchError::AlreadyArmed`] when a view is bound already.
    pub fn bind(&self, view: Arc<dyn Fn() -> u64 + Send + Sync>) -> Result<(), SwitchError> {
        self.view.set(view).map_err(|_| SwitchError::AlreadyArmed)
    }

    /// The figure the publisher is seeded with at the flip (M-2): bytes the
    /// engine admitted that sit in cuts already (`admitted - journal_charged`).
    /// `admitted` is read first and `charged` second, so a write racing the
    /// two reads makes the baseline lower and `unsynced` higher, never the
    /// reverse. Call it under the control hold: no cut moves bytes between
    /// the two figures meanwhile.
    pub fn baseline(admitted: impl FnOnce() -> u64, charged: impl FnOnce() -> u64) -> u64 {
        let a = admitted();
        let c = charged();
        a.saturating_sub(c)
    }
}

impl std::fmt::Debug for EngineAdmitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineAdmitted")
            .field("bound", &self.view.get().is_some())
            .finish()
    }
}

impl AdmittedBytes for EngineAdmitted {
    fn admitted(&self) -> u64 {
        self.view.get().map_or(0, |f| f())
    }
}
