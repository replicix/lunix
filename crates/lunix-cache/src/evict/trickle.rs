//! The idle trickle's thread (M12, design section 6): `lunix-evict`, owned by
//! the [`Evictor`] and joined by its `shutdown`.
//!
//! The thread sleeps on a condvar for `EvictConfig::trickle_interval` and
//! then runs one level-triggered tick ([`Evictor::trickle_tick`]): the tick
//! reads the ledger afresh, remembers nothing, and loops by itself **while it
//! frees bytes** (Fable S10), so a pass that made progress is not followed by
//! a sleep. A tick that frees nothing ends, and the thread waits one interval:
//! there is no busy loop. The stop flag is read between passes and wakes the
//! sleep, so `shutdown` is prompt.
//!
//! The thread holds only a `Weak<Evictor>`: dropping the last handle ends it
//! even if nobody called `shutdown`.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use lunix_iface::space::Freed;
use lunix_iface::{Error, Result};

use super::marks::Marks;
use super::steps::{bump, pass_guard, Evictor};

#[derive(Debug, Default)]
struct Flags {
    stop: bool,
    wake: bool,
}

#[derive(Debug, Default)]
struct Signal {
    flags: Mutex<Flags>,
    cv: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Signal {
    /// Sleeps up to `interval`, or until woken. False: stop was requested.
    fn wait(&self, interval: Duration) -> bool {
        let g = lock(&self.flags);
        let (mut g, _timed_out) = self
            .cv
            .wait_timeout_while(g, interval, |f| !f.stop && !f.wake)
            .unwrap_or_else(PoisonError::into_inner);
        g.wake = false;
        !g.stop
    }

    fn stopped(&self) -> bool {
        lock(&self.flags).stop
    }
}

/// The thread and its signal.
#[derive(Debug, Default)]
pub(super) struct Trickle {
    sig: Arc<Signal>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Trickle {
    /// Starts the thread. `interval` is above zero (the caller checked).
    pub(super) fn start(&self, ev: Weak<Evictor>, interval: Duration) -> Result<()> {
        let sig = Arc::clone(&self.sig);
        let handle = std::thread::Builder::new()
            .name("lunix-evict".into())
            .spawn(move || run(&sig, &ev, interval))
            .map_err(Error::Io)?;
        *lock(&self.handle) = Some(handle);
        Ok(())
    }

    /// Runs a tick now instead of at the end of the interval.
    pub(super) fn wake(&self) {
        lock(&self.sig.flags).wake = true;
        self.sig.cv.notify_all();
    }

    /// Stops the thread and joins it. Idempotent.
    pub(super) fn stop(&self) {
        lock(&self.sig.flags).stop = true;
        self.sig.cv.notify_all();
        let handle = lock(&self.handle).take();
        if let Some(h) = handle {
            // A thread that panicked has nothing more to say here: its panic
            // was reported by the runtime.
            if h.thread().id() != std::thread::current().id() && h.join().is_err() {
                tracing::error!("evict: the trickle thread panicked");
            }
        }
    }
}

fn run(sig: &Signal, ev: &Weak<Evictor>, interval: Duration) {
    while sig.wait(interval) {
        let Some(ev) = ev.upgrade() else { return };
        if let Err(e) = ev.trickle_until(&|| sig.stopped()) {
            tracing::warn!(error = %e, "evict: a trickle tick failed; the next one starts afresh");
        }
    }
}

impl Evictor {
    /// One idle-trickle tick, to completion: when the used bytes are above the
    /// high mark and no request is parked, slices of one batch go to the cache
    /// pass, then to the segment pass, until the used bytes are at or below
    /// LOW, a slice frees nothing, a request parks or a step holds the pass.
    /// Returns the bytes freed.
    ///
    /// # Errors
    /// The first error of a pass; what was freed before it stays freed.
    pub fn trickle_tick(&self) -> Result<Freed> {
        self.trickle_until(&|| false)
    }

    /// [`trickle_tick`](Self::trickle_tick) that also stops, between slices,
    /// when `stop` says so.
    pub(super) fn trickle_until(&self, stop: &dyn Fn() -> bool) -> Result<Freed> {
        bump(&self.counters.trickle_ticks);
        let mut total = 0u64;
        let mut started = false;
        while !stop() {
            if self.refused() {
                break;
            }
            let snap = self.gate.snapshot();
            if snap.waiters > 0 {
                // A parked write is the ladder's: its steps do the work.
                bump(&self.counters.trickle_waiter_skips);
                break;
            }
            let marks = Marks::of(&snap);
            let used = snap.used();
            // Above HIGH starts a tick; once started it goes on down to LOW
            // (the hysteresis), however far HIGH is behind.
            let to_low = marks.to_low(used);
            if to_low == 0 || (!started && !marks.trickle_due(used)) {
                break;
            }
            started = true;
            let slice = to_low.min(self.cache.batch_bytes());
            let Some(pass) = pass_guard(&self.pass) else {
                bump(&self.counters.trickle_busy_skips);
                break;
            };
            bump(&self.counters.trickle_slices);
            let mut freed = self.cache.evict(slice, &|| self.keep())?.0;
            if freed < slice {
                freed = freed.saturating_add(self.segments.evict(slice - freed)?.0);
            }
            drop(pass);
            if freed == 0 {
                break;
            }
            self.counters
                .trickle_freed
                .fetch_add(freed, Ordering::Relaxed);
            total = total.saturating_add(freed);
        }
        Ok(Freed(total))
    }
}
