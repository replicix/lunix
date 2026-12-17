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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use super::remotegc::backoff;
use crate::lock;

/// The first pause between two looks at a shared handle.
const FIRST_PAUSE: Duration = Duration::from_millis(1);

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
/// `finish`. Looks again after a doubling pause (from [`FIRST_PAUSE`], at most `cap`) as long as another
/// holder remains, and stops looking when `ending` is true: then the handle
/// and the hold are forgotten (dropping the hold under a running holder could
/// let it cut on a state the reconcile set aside; the process is ending
/// anyway).
pub fn drop_when_alone<T, H>(
    mut shared: Arc<T>,
    hold: H,
    finish: impl FnOnce(T, H),
    ending: &dyn Fn() -> bool,
    cap: Duration,
) -> Alone {
    let mut tries = 0u32;
    loop {
        match Arc::try_unwrap(shared) {
            Ok(alone) => {
                finish(alone, hold);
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

/// The volumes whose `LOCK` an abandoned engine still holds, and why.
#[derive(Debug, Default)]
pub struct Graveyard {
    locked: Mutex<BTreeMap<PathBuf, String>>,
}

impl Graveyard {
    /// An empty graveyard.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Why the volume at `voldir` is locked by a stuck engine, if it is.
    #[must_use]
    pub fn why(&self, voldir: &Path) -> Option<String> {
        lock(&self.locked).get(voldir).cloned()
    }

    /// Records `voldir` as locked and runs `run` (a [`drop_when_alone`] over
    /// the stuck engine) on a thread of its own; the entry goes when `run`
    /// ended. The thread is not joined by anyone: it ends when the engine is
    /// alone or the process is ending.
    ///
    /// # Errors
    /// The thread could not be started. Nothing is recorded, and `run` (the
    /// engine and its hold) is forgotten, never dropped: the volume stays
    /// locked until the process ends, as before the graveyard.
    pub fn entomb(
        self: &Arc<Self>,
        voldir: PathBuf,
        why: String,
        run: Box<dyn FnOnce() -> Alone + Send>,
    ) -> std::io::Result<JoinHandle<Alone>> {
        lock(&self.locked).insert(voldir.clone(), why);
        // The closure owns the engine and its hold: it travels in a slot so a
        // failed spawn can take it back and forget it instead of dropping it.
        let slot = Arc::new(Mutex::new(Some(run)));
        let theirs = Arc::clone(&slot);
        let me = Arc::clone(self);
        let key = voldir.clone();
        let spawned = std::thread::Builder::new()
            .name("lunixd-graveyard".into())
            .spawn(move || {
                let taken = lock(&theirs).take();
                let end = taken.map_or(Alone::Exiting, |run| run());
                lock(&me.locked).remove(&key);
                end
            });
        if spawned.is_err() {
            lock(&self.locked).remove(&voldir);
            std::mem::forget(lock(&slot).take());
        }
        spawned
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

    /// The graveyard names the volume while the thread runs and forgets it when
    /// the handle was dropped.
    #[test]
    fn the_graveyard_says_why_until_the_engine_is_dropped() {
        let yard = Graveyard::new();
        let dir = PathBuf::from("/vol/a");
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
            .entomb(dir.clone(), "an engine is in use".to_owned(), run)
            .expect("the thread");
        assert_eq!(yard.why(&dir).as_deref(), Some("an engine is in use"));
        assert_eq!(yard.why(Path::new("/vol/b")), None);
        std::thread::sleep(Duration::from_millis(60));
        assert!(!done.load(Ordering::SeqCst), "dropped under another holder");
        drop(other);
        assert_eq!(handle.join().expect("the thread"), Alone::Dropped);
        assert!(done.load(Ordering::SeqCst));
        assert_eq!(yard.why(&dir), None, "the volume is free again");
    }
}
