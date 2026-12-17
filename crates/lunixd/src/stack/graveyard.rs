//! The engines an abandoned attach round could not stop, and why their volumes
//! stay locked (M17 run B, design 3.1).
//!
//! A round the reconcile abandons gives its engine up (`Engine::abandon`),
//! which needs the engine alone. When something else still holds it after the
//! wait (a borrow, a collector unit stuck in I/O), the hold must stay in force
//! and `LOCK` stays taken: the safe side. Before M17 both were leaked until a
//! restart. Now the engine goes to a thread that retries [`drop_when_alone`]
//! with a growing pause until it is alone (then it is abandoned as a round
//! would have, `LOCK` is free) or the process is ending (then it is forgotten:
//! nothing outlives the process). Meanwhile the [`Graveyard`] says why the
//! volume is locked, so the next attach answers `Busy` with the reason instead
//! of a bare "locked".
//!
//! An entry goes only when the engine was dropped (a drop guard on the
//! thread): when the process is ending, or the thread could not start, the
//! engine is forgotten and the entry stays, with the reason "until restart".

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use lunix_format::VolumeUuid;

use super::remotegc::backoff;
use crate::lock;

/// The first pause between two looks at a shared handle.
const FIRST_PAUSE: Duration = Duration::from_millis(1);

/// What a volume says once its stuck engine can no longer be dropped by this
/// process (forgotten at the end of the process, or no thread to drop it).
pub const UNTIL_RESTART: &str = "an engine of an earlier, abandoned attach round could not be dropped by this daemon: the volume stays locked until the daemon restarts";

/// How [`drop_when_alone`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Alone {
    /// Nothing else held the handle: it was taken and finished.
    Dropped,
    /// The process is ending: the handle and its hold were forgotten, never
    /// dropped under another holder.
    Exiting,
}

/// Takes `shared` once nothing else holds it and gives it, with `hold`, to
/// `finish`. Looks again after a doubling pause (from [`FIRST_PAUSE`], at most
/// `cap`, never less than [`FIRST_PAUSE`]: a zero `cap` would spin) as long as
/// another holder remains, and stops looking when `ending` is true: then the
/// handle and the hold are forgotten (dropping the hold under a running
/// holder could let it cut on a state the reconcile set aside; the process is
/// ending anyway). A `finish` that panics has consumed the handle and the hold
/// (they were dropped while it unwound), so the answer is still
/// [`Alone::Dropped`].
pub fn drop_when_alone<T, H>(
    mut shared: Arc<T>,
    hold: H,
    finish: impl FnOnce(T, H),
    ending: &dyn Fn() -> bool,
    cap: Duration,
) -> Alone {
    let cap = cap.max(FIRST_PAUSE);
    let mut tries = 0u32;
    loop {
        match Arc::try_unwrap(shared) {
            Ok(alone) => {
                let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    finish(alone, hold);
                }));
                if finished.is_err() {
                    tracing::error!(
                        "finishing the stuck engine panicked: it was dropped while unwinding"
                    );
                }
                return Alone::Dropped;
            }
            Err(still) => {
                if ending() {
                    std::mem::forget(hold);
                    std::mem::forget(still);
                    return Alone::Exiting;
                }
                shared = still;
                std::thread::sleep(backoff(FIRST_PAUSE, tries).min(cap));
                tries = tries.saturating_add(1);
            }
        }
    }
}

// Test seam: the next `entomb` of the thread finds no thread to spawn.
#[cfg(test)]
thread_local! {
    static NO_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The volumes whose `LOCK` an abandoned engine still holds, and why. Keyed by
/// the volume's uuid: two paths to one volume name one entry.
pub struct Graveyard {
    locked: Mutex<BTreeMap<VolumeUuid, String>>,
    /// True when the whole daemon is ending (its exit flag; never a quiesce
    /// that may be called off, never one attach's cancel).
    ending: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl std::fmt::Debug for Graveyard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Graveyard")
            .field("locked", &*lock(&self.locked))
            .finish_non_exhaustive()
    }
}

/// Takes the entry of its volume off, or says "until restart", when the
/// thread ends: by unwinding or without having dropped the engine, the engine
/// may still hold `LOCK`.
struct Entry {
    yard: Arc<Graveyard>,
    volume: VolumeUuid,
    dropped: bool,
}

impl Drop for Entry {
    fn drop(&mut self) {
        let mut g = lock(&self.yard.locked);
        if self.dropped {
            g.remove(&self.volume);
        } else {
            g.insert(self.volume, UNTIL_RESTART.to_owned());
        }
    }
}

impl Graveyard {
    /// An empty graveyard whose threads give up when `ending` is true.
    #[must_use]
    pub fn new(ending: Arc<dyn Fn() -> bool + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            locked: Mutex::new(BTreeMap::new()),
            ending,
        })
    }

    /// The exit check the graveyard's threads use.
    #[must_use]
    pub fn ending(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::clone(&self.ending)
    }

    /// Why the volume `volume` is locked by a stuck engine, if it is.
    #[must_use]
    pub fn why(&self, volume: &VolumeUuid) -> Option<String> {
        lock(&self.locked).get(volume).cloned()
    }

    /// Records `volume` as locked and runs `run` (a [`drop_when_alone`] over
    /// the stuck engine) on a thread of its own. The entry goes only when `run`
    /// answered [`Alone::Dropped`]; on [`Alone::Exiting`], a panic outside the
    /// finish, or a thread that did not start, it stays with [`UNTIL_RESTART`].
    /// The thread is not joined by anyone: it ends when the engine is alone or
    /// the process is ending.
    ///
    /// # Errors
    /// The thread could not be started. `run` (the engine and its hold) is
    /// forgotten, never dropped, and the entry stays with [`UNTIL_RESTART`]:
    /// the volume stays locked until the process ends, as before the
    /// graveyard.
    pub fn entomb(
        self: &Arc<Self>,
        volume: VolumeUuid,
        why: String,
        run: Box<dyn FnOnce() -> Alone + Send>,
    ) -> std::io::Result<JoinHandle<Alone>> {
        lock(&self.locked).insert(volume, why);
        // The closure owns the engine and its hold: it travels in a slot so a
        // failed spawn can take it back and forget it instead of dropping it.
        let slot = Arc::new(Mutex::new(Some(run)));
        let theirs = Arc::clone(&slot);
        let entry = Entry {
            yard: Arc::clone(self),
            volume,
            dropped: false,
        };
        let spawned = Self::spawn(move || {
            // The whole guard moves into the thread (a closure would capture
            // just the field it assigns).
            let mut guard = entry;
            let taken = lock(&theirs).take();
            let end = taken.map_or(Alone::Exiting, |run| run());
            guard.dropped = end == Alone::Dropped;
            end
        });
        if spawned.is_err() {
            // The closure (and the guard it owns) was dropped with the failed
            // spawn: the guard already wrote "until restart".
            std::mem::forget(lock(&slot).take());
        }
        spawned
    }

    fn spawn(f: impl FnOnce() -> Alone + Send + 'static) -> std::io::Result<JoinHandle<Alone>> {
        #[cfg(test)]
        if NO_THREAD.with(|f| f.replace(false)) {
            return Err(std::io::Error::other("no thread (test)"));
        }
        std::thread::Builder::new()
            .name("lunixd-graveyard".into())
            .spawn(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A value that says when it is dropped.
    struct Flag(Arc<AtomicBool>);

    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    const CAP: Duration = Duration::from_millis(20);

    /// Another holder lets go after a while: the handle is finished (not
    /// forgotten), after at least one look that found it shared.
    #[test]
    fn a_shared_handle_is_finished_once_the_other_holder_lets_go() {
        let dropped = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Flag(Arc::clone(&dropped)));
        let other = Arc::clone(&shared);
        let looks = AtomicUsize::new(0);
        // Asked once per look that found the handle shared.
        let ending = || {
            looks.fetch_add(1, Ordering::SeqCst);
            false
        };
        let helper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(other);
        });
        let finished = Arc::new(AtomicBool::new(false));
        let f = Arc::clone(&finished);
        let end = drop_when_alone(
            shared,
            "hold",
            move |flag, hold| {
                assert_eq!(hold, "hold");
                drop(flag);
                f.store(true, Ordering::SeqCst);
            },
            &ending,
            CAP,
        );
        helper.join().expect("the other holder");
        assert_eq!(end, Alone::Dropped);
        assert!(finished.load(Ordering::SeqCst), "finish ran");
        assert!(dropped.load(Ordering::SeqCst), "the handle was dropped");
        assert!(
            looks.load(Ordering::SeqCst) >= 1,
            "state exists: it looked at a shared handle before it was alone"
        );
    }

    /// The process is ending while another holder remains: nothing is dropped
    /// under it (the hold would let a cut start), both are forgotten.
    #[test]
    fn an_ending_process_forgets_the_handle_and_its_hold() {
        let dropped = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Flag(Arc::clone(&dropped)));
        let _other = Arc::clone(&shared);
        let hold = Flag(Arc::clone(&dropped));
        let end = drop_when_alone(
            shared,
            hold,
            |_, _| panic!("not alone: nothing is finished"),
            &|| true,
            CAP,
        );
        assert_eq!(end, Alone::Exiting);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "the handle or the hold was dropped under another holder"
        );
    }

    fn vol(n: u8) -> VolumeUuid {
        VolumeUuid([n; 16])
    }

    fn never() -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::new(|| false)
    }

    /// The graveyard names the volume while the thread runs and forgets it when
    /// the handle was dropped.
    #[test]
    fn the_graveyard_says_why_until_the_engine_is_dropped() {
        let yard = Graveyard::new(never());
        let shared = Arc::new(5u32);
        let other = Arc::clone(&shared);
        let done = Arc::new(AtomicBool::new(false));
        let d = Arc::clone(&done);
        let run: Box<dyn FnOnce() -> Alone + Send> = Box::new(move || {
            drop_when_alone(
                shared,
                (),
                move |_, ()| d.store(true, Ordering::SeqCst),
                &|| false,
                CAP,
            )
        });
        let handle = yard
            .entomb(vol(1), "an engine is in use".to_owned(), run)
            .expect("the thread");
        assert_eq!(yard.why(&vol(1)).as_deref(), Some("an engine is in use"));
        assert_eq!(yard.why(&vol(2)), None);
        std::thread::sleep(Duration::from_millis(60));
        assert!(!done.load(Ordering::SeqCst), "dropped under another holder");
        drop(other);
        assert_eq!(handle.join().expect("the thread"), Alone::Dropped);
        assert!(done.load(Ordering::SeqCst));
        assert_eq!(yard.why(&vol(1)), None, "the volume is free again");
    }

    /// S3: the process is ending while the engine is still shared: it is
    /// forgotten (its `LOCK` stays), so the entry stays too, with the reason
    /// "until restart", not the old text and not nothing.
    #[test]
    fn an_exiting_process_keeps_the_entry_until_restart() {
        let yard = Graveyard::new(never());
        let dropped = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Flag(Arc::clone(&dropped)));
        let _other = Arc::clone(&shared);
        let run: Box<dyn FnOnce() -> Alone + Send> = Box::new(move || {
            drop_when_alone(shared, (), |_, ()| panic!("not alone"), &|| true, CAP)
        });
        let handle = yard
            .entomb(vol(1), "an engine is in use".to_owned(), run)
            .expect("the thread");
        assert_eq!(handle.join().expect("the thread"), Alone::Exiting);
        assert_eq!(yard.why(&vol(1)).as_deref(), Some(UNTIL_RESTART));
        assert!(!dropped.load(Ordering::SeqCst), "the engine was forgotten");
    }

    /// S3: no thread to run the drop: the engine is forgotten, never dropped,
    /// and the entry says "until restart".
    #[test]
    fn a_failed_spawn_keeps_the_entry_until_restart_and_forgets_the_engine() {
        let yard = Graveyard::new(never());
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Flag(Arc::clone(&dropped));
        let run: Box<dyn FnOnce() -> Alone + Send> = Box::new(move || {
            let _held = flag;
            Alone::Dropped
        });
        NO_THREAD.with(|f| f.set(true));
        let err = yard
            .entomb(vol(1), "an engine is in use".to_owned(), run)
            .expect_err("no thread");
        assert_eq!(err.to_string(), "no thread (test)");
        assert_eq!(yard.why(&vol(1)).as_deref(), Some(UNTIL_RESTART));
        assert!(!dropped.load(Ordering::SeqCst), "the engine was dropped");
    }

    /// S3: a panic while finishing (`Engine::abandon`) has consumed the engine
    /// and its hold, so the volume is free: the entry goes with it (no `Busy`
    /// over a free `LOCK`).
    #[test]
    fn a_panic_while_finishing_frees_the_volume_and_its_entry() {
        let yard = Graveyard::new(never());
        let dropped = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Flag(Arc::clone(&dropped)));
        let run: Box<dyn FnOnce() -> Alone + Send> = Box::new(move || {
            drop_when_alone(
                shared,
                (),
                |engine, ()| {
                    let _owned = engine;
                    panic!("test: abandon panics")
                },
                &|| false,
                CAP,
            )
        });
        let handle = yard
            .entomb(vol(1), "an engine is in use".to_owned(), run)
            .expect("the thread");
        assert_eq!(handle.join().expect("the thread"), Alone::Dropped);
        assert!(dropped.load(Ordering::SeqCst), "the engine was dropped");
        assert_eq!(yard.why(&vol(1)), None, "no Busy over a free LOCK");
    }

    /// S3: a panic elsewhere in the thread (here the exit check) leaves the
    /// engine where it may still hold `LOCK`: the entry stays, "until restart".
    #[test]
    fn a_panic_before_the_engine_was_taken_keeps_the_entry() {
        let yard = Graveyard::new(never());
        let shared = Arc::new(5u32);
        let _other = Arc::clone(&shared);
        let run: Box<dyn FnOnce() -> Alone + Send> = Box::new(move || {
            drop_when_alone(
                shared,
                (),
                |_, ()| (),
                &|| panic!("test: the exit check panics"),
                CAP,
            )
        });
        let handle = yard
            .entomb(vol(1), "an engine is in use".to_owned(), run)
            .expect("the thread");
        assert!(handle.join().is_err(), "the thread panicked");
        assert_eq!(yard.why(&vol(1)).as_deref(), Some(UNTIL_RESTART));
    }

    /// NIT: a zero poll is floored: the look at a shared handle sleeps, it does
    /// not spin.
    #[test]
    fn a_zero_cap_does_not_busy_spin() {
        let shared = Arc::new(5u32);
        let other = Arc::clone(&shared);
        let looks = AtomicUsize::new(0);
        let ending = || {
            looks.fetch_add(1, Ordering::SeqCst);
            false
        };
        let helper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(other);
        });
        let end = drop_when_alone(shared, (), |_, ()| (), &ending, Duration::ZERO);
        helper.join().expect("the other holder");
        assert_eq!(end, Alone::Dropped);
        let n = looks.load(Ordering::SeqCst);
        assert!(
            (1..1000).contains(&n),
            "{n} looks in 100 ms: expected one per millisecond at most"
        );
    }
}
