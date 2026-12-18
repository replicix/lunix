//! The reaper's queue and its one worker thread (stage B of design 5.1).
//!
//! One mutex guards the queue, the set of unsettled keys and the results; it
//! is a leaf (nothing is called while it is held, and the worker never holds
//! it across a request). The queue has the condemned list's own bound, so it
//! can be full only when the list is, and a full queue refuses (fail closed:
//! the object stays listed and is queued again by a later step). Results that
//! nobody has taken count against the same bound, so an undrained result list
//! cannot grow without limit.
//!
//! The set of unsettled keys is shared by both entry paths ([`Queue::submit`]
//! and [`Queue::hold`], the latter for `delete_batch`): a key is in at most
//! one path at a time, and at most **one commit key** is unsettled in all
//! (review 45 S2; the commit sequence of design 8 is one at a time).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use lunix_iface::clock::Clock;
use lunix_iface::gc::RemoteKey;

use super::deleter::{Deleter, Item};
use super::keys::{self, Kind};
use super::{CancelFlag, Outcome, Settled, SubmitError, Unsent};

struct Job {
    key: RemoteKey,
    cancel: CancelFlag,
}

struct State {
    queue: VecDeque<Job>,
    /// Every key that is queued or running, with its flag.
    unsettled: HashMap<RemoteKey, CancelFlag>,
    /// How many of `unsettled` are commit keys.
    commits: usize,
    /// The keys of `unsettled` that a synchronous batch holds (not the
    /// worker's): a dying worker leaves them to their own call.
    batch_held: HashSet<RemoteKey>,
    /// Each result with the time it settled (the queue's clock).
    results: Vec<(Settled, Duration)>,
    closed: bool,
}

fn is_commit(key: &RemoteKey) -> bool {
    keys::classify(key.as_str()).is_some_and(|p| p.kind == Kind::Commit)
}

impl State {
    fn register(&mut self, key: &RemoteKey) -> CancelFlag {
        let flag = CancelFlag::default();
        self.unsettled.insert(key.clone(), flag.clone());
        if is_commit(key) {
            self.commits = self.commits.saturating_add(1);
        }
        flag
    }

    fn unregister(&mut self, key: &RemoteKey) {
        if self.unsettled.remove(key).is_some() && is_commit(key) {
            self.commits = self.commits.saturating_sub(1);
        }
    }
}

pub(crate) struct Queue {
    state: Mutex<State>,
    work: Condvar,
    settled: Condvar,
    cap: usize,
    /// The clock the lease and the backend run on: stamps each settle.
    clock: Arc<dyn Clock>,
    /// Read by the worker between keys so a close stops a long batch.
    closing: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Queue {
    pub(crate) fn new(cap: usize, clock: Arc<dyn Clock>) -> Self {
        Self {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                unsettled: HashMap::new(),
                commits: 0,
                batch_held: HashSet::new(),
                results: Vec::new(),
                closed: false,
            }),
            work: Condvar::new(),
            settled: Condvar::new(),
            cap,
            clock,
            closing: AtomicBool::new(false),
        }
    }

    /// Queues `key`. One unsettled entry per key (O10).
    pub(crate) fn submit(&self, key: RemoteKey) -> Result<CancelFlag, SubmitError> {
        let mut st = lock(&self.state);
        if st.closed {
            return Err(SubmitError::Closed);
        }
        if st.unsettled.contains_key(&key) {
            return Err(SubmitError::AlreadyQueued);
        }
        if is_commit(&key) && st.commits > 0 {
            return Err(SubmitError::CommitInFlight);
        }
        if st.queue.len().saturating_add(st.results.len()) >= self.cap {
            return Err(SubmitError::QueueFull);
        }
        let cancel = st.register(&key);
        st.queue.push_back(Job {
            key,
            cancel: cancel.clone(),
        });
        drop(st);
        self.work.notify_one();
        Ok(cancel)
    }

    /// Registers the keys of one synchronous batch as unsettled for the length
    /// of the call. A key already unsettled (queued, running, or earlier in the
    /// same batch), and a commit key while another commit key is unsettled,
    /// gets `None`: the caller reports it unsent. Release the `Some` keys with
    /// [`release`](Self::release).
    pub(crate) fn hold(&self, keys: &[RemoteKey]) -> Vec<Option<CancelFlag>> {
        let mut st = lock(&self.state);
        keys.iter()
            .map(|key| {
                if st.closed || st.unsettled.contains_key(key) || (is_commit(key) && st.commits > 0)
                {
                    None
                } else {
                    st.batch_held.insert(key.clone());
                    Some(st.register(key))
                }
            })
            .collect()
    }

    /// Ends a [`hold`](Self::hold) for the keys that were held.
    pub(crate) fn release<'a>(&self, keys: impl IntoIterator<Item = &'a RemoteKey>) {
        let mut st = lock(&self.state);
        for key in keys {
            st.batch_held.remove(key);
            st.unregister(key);
        }
        drop(st);
        self.settled.notify_all();
    }

    /// Sets the key's flag; true when the key is queued or running.
    pub(crate) fn cancel(&self, key: &RemoteKey) -> bool {
        match lock(&self.state).unsettled.get(key) {
            Some(flag) => {
                flag.cancel();
                true
            }
            None => false,
        }
    }

    /// Sets the key's flag and waits, at most `limit`, until its result is in
    /// the slot. True when the key is settled (or was never unsettled).
    pub(crate) fn cancel_and_wait(&self, key: &RemoteKey, limit: Duration) -> bool {
        let st = lock(&self.state);
        if let Some(flag) = st.unsettled.get(key) {
            flag.cancel();
        }
        let (st, timeout) = self
            .settled
            .wait_timeout_while(st, limit, |s| s.unsettled.contains_key(key))
            .unwrap_or_else(|p| p.into_inner());
        drop(st);
        !timeout.timed_out()
    }

    /// Waits at most `limit` until no key is unsettled; true when idle.
    pub(crate) fn wait_idle(&self, limit: Duration) -> bool {
        let st = lock(&self.state);
        let (st, timeout) = self
            .settled
            .wait_timeout_while(st, limit, |s| !s.unsettled.is_empty())
            .unwrap_or_else(|p| p.into_inner());
        drop(st);
        !timeout.timed_out()
    }

    /// The unsettled keys that belong to the worker (queued or running), not
    /// to a synchronous batch.
    fn worker_keys(&self) -> Vec<RemoteKey> {
        let st = lock(&self.state);
        st.unsettled
            .keys()
            .filter(|k| !st.batch_held.contains(*k))
            .cloned()
            .collect()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    pub(crate) fn drain(&self) -> Vec<(Settled, Duration)> {
        std::mem::take(&mut lock(&self.state).results)
    }

    pub(crate) fn pending(&self) -> usize {
        lock(&self.state).unsettled.len()
    }

    fn settle(&self, key: RemoteKey, outcome: Outcome) {
        // The real settle, read here and never at the drain (a held drain must
        // not move it). Read before the lock: the lock is a leaf.
        let at = self.clock.monotonic();
        let mut st = lock(&self.state);
        st.unregister(&key);
        st.results.push((Settled { key, outcome }, at));
        drop(st);
        self.settled.notify_all();
    }

    /// Stops accepting work and settles what is queued as unsent. A running
    /// batch stops at its next key.
    pub(crate) fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let at = self.clock.monotonic();
        let mut st = lock(&self.state);
        st.closed = true;
        let drained: Vec<Job> = st.queue.drain(..).collect();
        for job in drained {
            st.unregister(&job.key);
            st.results.push((
                Settled {
                    key: job.key,
                    outcome: Outcome::Unsent(Unsent::Closed),
                },
                at,
            ));
        }
        drop(st);
        self.work.notify_all();
        self.settled.notify_all();
    }

    /// The next batch: everything queued, waiting for work. `None` once the
    /// queue is closed and empty.
    fn next_batch(&self) -> Option<Vec<Job>> {
        let mut st = lock(&self.state);
        loop {
            if !st.queue.is_empty() {
                return Some(st.queue.drain(..).collect());
            }
            if st.closed {
                return None;
            }
            st = self.work.wait(st).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// Settles whatever is still unsettled when the worker ends, however it ends
/// (a panic included): a key whose DELETE may have gone out is ambiguous, the
/// rest are unsent, and nobody waits for a result that cannot come.
struct Ending {
    queue: Arc<Queue>,
    deleter: Arc<Deleter>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        self.queue.close();
        for key in self.queue.worker_keys() {
            let outcome = if self.deleter.may_have_sent(&key) {
                Outcome::Ambiguous
            } else {
                Outcome::Unsent(Unsent::Closed)
            };
            self.queue.settle(key, outcome);
        }
    }
}

/// The worker body.
pub(crate) fn run(queue: &Arc<Queue>, deleter: &Arc<Deleter>) {
    let _ending = Ending {
        queue: Arc::clone(queue),
        deleter: Arc::clone(deleter),
    };
    while let Some(jobs) = queue.next_batch() {
        let items: Vec<Item<'_>> = jobs
            .iter()
            .map(|j| Item {
                key: &j.key,
                cancel: Some(&j.cancel),
            })
            .collect();
        let fence = deleter.batch_fence(None);
        let stop = || queue.closing.load(Ordering::SeqCst);
        deleter.run_batch(fence, &items, &stop, &mut |i, outcome| {
            if let Some(job) = jobs.get(i) {
                queue.settle(job.key.clone(), outcome);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock() -> Arc<dyn Clock> {
        Arc::new(lunix_iface::clock::SystemClock)
    }

    fn key(n: u64) -> RemoteKey {
        let raw = lunix_format::ObjId::new(1, n).expect("id").raw();
        RemoteKey::new(format!("segments/{raw:016x}")).expect("key")
    }

    fn ckey(n: u64) -> RemoteKey {
        RemoteKey::new(format!("commits/{n:016x}")).expect("key")
    }

    /// O10 and the bound: one unsettled entry per key, a full queue refuses
    /// and keeps nothing, a closed queue settles what it holds as unsent.
    #[test]
    fn queue_bound_duplicates_and_close() {
        let q = Queue::new(2, clock());
        let first = q.submit(key(1)).expect("room");
        q.submit(key(2)).expect("room");
        assert_eq!(q.pending(), 2, "existence: both are unsettled");
        assert_eq!(q.submit(key(1)).unwrap_err(), SubmitError::AlreadyQueued);
        assert_eq!(q.submit(key(3)).unwrap_err(), SubmitError::QueueFull);
        assert_eq!(q.pending(), 2, "a refused key leaves no trace");
        assert!(q.cancel(&key(1)) && first.is_cancelled());
        assert!(!q.cancel(&key(9)), "an unknown key has no flag");
        q.close();
        assert_eq!(q.submit(key(4)).unwrap_err(), SubmitError::Closed);
        let mut done: Vec<Settled> = q.drain().into_iter().map(|(s, _)| s).collect();
        done.sort_by(|a, b| a.key.cmp(&b.key));
        assert_eq!(
            done,
            vec![
                Settled {
                    key: key(1),
                    outcome: Outcome::Unsent(Unsent::Closed)
                },
                Settled {
                    key: key(2),
                    outcome: Outcome::Unsent(Unsent::Closed)
                },
            ]
        );
        assert_eq!(q.pending(), 0);
        assert!(q.next_batch().is_none(), "closed and empty ends the worker");
    }

    /// A wait that nobody satisfies ends at its bound and says so.
    #[test]
    fn waits_are_bounded() {
        let q = Queue::new(2, clock());
        q.submit(key(1)).expect("room");
        assert!(!q.wait_idle(Duration::from_millis(20)));
        assert!(!q.cancel_and_wait(&key(1), Duration::from_millis(20)));
        assert!(
            q.cancel_and_wait(&key(7), Duration::from_millis(20)),
            "never queued: nothing to wait for"
        );
    }

    /// N5: results nobody took count against the bound.
    #[test]
    fn undrained_results_are_bounded() {
        let q = Queue::new(2, clock());
        q.submit(key(1)).expect("room");
        q.submit(key(2)).expect("room");
        assert_eq!(q.submit(key(3)).unwrap_err(), SubmitError::QueueFull);
        let jobs = q.next_batch().expect("two jobs");
        assert_eq!(jobs.len(), 2);
        for job in jobs {
            q.settle(job.key, Outcome::Deleted);
        }
        assert_eq!(
            q.submit(key(3)).unwrap_err(),
            SubmitError::QueueFull,
            "two results nobody took are the bound"
        );
        assert_eq!(q.drain().len(), 2);
        q.submit(key(3))
            .expect("room again once the results were taken");
    }

    /// A dying worker settles its own keys only, never a batch's.
    #[test]
    fn the_worker_owns_only_its_keys() {
        let q = Queue::new(8, clock());
        q.submit(key(1)).expect("queued");
        let held = q.hold(&[key(2)]);
        assert!(held[0].is_some(), "existence: the batch holds its key");
        assert_eq!(q.worker_keys(), vec![key(1)]);
    }

    /// S2: one commit key unsettled in all, across `submit` and `hold`.
    #[test]
    fn one_commit_key_in_flight_in_all() {
        let q = Queue::new(8, clock());
        q.submit(ckey(1)).expect("the first commit");
        assert_eq!(q.submit(ckey(2)).unwrap_err(), SubmitError::CommitInFlight);
        let held = q.hold(&[ckey(2), ckey(1)]);
        assert!(held.iter().all(Option::is_none), "held by the queue");
        q.settle(ckey(1), Outcome::Deleted);
        let held = q.hold(&[ckey(2), ckey(2)]);
        assert_eq!(
            held.iter().map(Option::is_some).collect::<Vec<_>>(),
            vec![true, false],
            "the second occurrence of a key is not held"
        );
        assert_eq!(q.submit(ckey(3)).unwrap_err(), SubmitError::CommitInFlight);
        q.release([&ckey(2)]);
        q.submit(ckey(3)).expect("free again");
    }
}
