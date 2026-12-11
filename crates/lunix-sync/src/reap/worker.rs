//! The reaper's queue and its one worker thread (stage B of design 5.1).
//!
//! One mutex guards the queue, the set of unsettled keys and the results; it
//! is a leaf (nothing is called while it is held, and the worker never holds
//! it across a request). The queue has the condemned list's own bound, so it
//! can be full only when the list is, and a full queue refuses (fail closed:
//! the object stays listed and is queued again by a later step).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use lunix_iface::gc::RemoteKey;

use super::deleter::{Deleter, Item};
use super::{CancelFlag, Outcome, Settled, SubmitError, Unsent};

struct Job {
    key: RemoteKey,
    cancel: CancelFlag,
}

struct State {
    queue: VecDeque<Job>,
    /// Every key that is queued or running, with its flag.
    unsettled: HashMap<RemoteKey, CancelFlag>,
    results: Vec<Settled>,
    closed: bool,
}

pub(crate) struct Queue {
    state: Mutex<State>,
    work: Condvar,
    settled: Condvar,
    cap: usize,
    /// Read by the worker between keys so a close stops a long batch.
    closing: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Queue {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                unsettled: HashMap::new(),
                results: Vec::new(),
                closed: false,
            }),
            work: Condvar::new(),
            settled: Condvar::new(),
            cap,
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
        if st.queue.len() >= self.cap {
            return Err(SubmitError::QueueFull);
        }
        let cancel = CancelFlag::default();
        st.unsettled.insert(key.clone(), cancel.clone());
        st.queue.push_back(Job {
            key,
            cancel: cancel.clone(),
        });
        drop(st);
        self.work.notify_one();
        Ok(cancel)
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

    pub(crate) fn is_closed(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    pub(crate) fn drain(&self) -> Vec<Settled> {
        std::mem::take(&mut lock(&self.state).results)
    }

    pub(crate) fn pending(&self) -> usize {
        lock(&self.state).unsettled.len()
    }

    fn settle(&self, key: RemoteKey, outcome: Outcome) {
        let mut st = lock(&self.state);
        st.unsettled.remove(&key);
        st.results.push(Settled { key, outcome });
        drop(st);
        self.settled.notify_all();
    }

    /// Stops accepting work and settles what is queued as unsent. A running
    /// batch stops at its next key.
    pub(crate) fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let mut st = lock(&self.state);
        st.closed = true;
        let drained: Vec<Job> = st.queue.drain(..).collect();
        for job in drained {
            st.unsettled.remove(&job.key);
            st.results.push(Settled {
                key: job.key,
                outcome: Outcome::Unsent(Unsent::Closed),
            });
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
        let left: Vec<RemoteKey> = lock(&self.queue.state).unsettled.keys().cloned().collect();
        for key in left {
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

    fn key(n: u64) -> RemoteKey {
        RemoteKey::new(format!("commits/{n:016x}")).expect("key")
    }

    /// O10 and the bound: one unsettled entry per key, a full queue refuses
    /// and keeps nothing, a closed queue settles what it holds as unsent.
    #[test]
    fn queue_bound_duplicates_and_close() {
        let q = Queue::new(2);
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
        let mut done = q.drain();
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
        let q = Queue::new(2);
        q.submit(key(1)).expect("room");
        assert!(!q.wait_idle(Duration::from_millis(20)));
        assert!(!q.cancel_and_wait(&key(1), Duration::from_millis(20)));
        assert!(
            q.cancel_and_wait(&key(7), Duration::from_millis(20)),
            "never queued: nothing to wait for"
        );
    }
}
