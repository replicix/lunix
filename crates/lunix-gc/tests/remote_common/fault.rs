//! The fault store of the M14 run F rig: the bucket's object set, shared by
//! every owner of a test, with the faults of design section 15 on DELETE and
//! LIST (`Status`, `Timeout`, `AppliedThen`, `Hold`).
//!
//! It has no thread and no gate: a held DELETE is a request that is on the
//! wire and has not landed yet, and `release_held` is the moment it lands. A
//! test that has to be deterministic about "late" never sleeps.
#![allow(dead_code, reason = "each test binary uses part of the rig")]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use lunix_format::segment::FooterBody;

/// What the store does with the next matching DELETE.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    /// The request fails before it is applied (a 5xx the backend gave up on).
    Status,
    /// The request is lost: not applied, no answer.
    Timeout,
    /// The request is applied and the caller sees an error: the object is
    /// gone and the sender cannot tell.
    AppliedThen,
    /// The request is on the wire and lands only at `release_held`; the
    /// sender sees no answer.
    Hold,
}

/// What a DELETE answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Deleted {
    /// The object was there and is gone.
    Applied,
    /// The key was not there (a 200 for a missing key).
    Missing,
    /// The sender saw no usable answer; the request may or may not land
    /// (`Held`: later; `AppliedThen`: it already did).
    Ambiguous,
}

#[derive(Default)]
struct Inner {
    objects: BTreeMap<String, u64>,
    /// `(key filter, fault)`; the first entry that matches is taken.
    script: VecDeque<(Option<String>, Fault)>,
    held: Vec<String>,
    /// Every DELETE that reached the store, in order, with its answer.
    log: Vec<(String, Deleted)>,
    /// Every key a DELETE actually removed (answered or not, held ones at
    /// their release), in order: the gate's log of destroyed objects.
    applied: Vec<String>,
    /// Scripted faults met, by kind (Status, Timeout, AppliedThen, Hold).
    tally: [u64; 4],
    /// LISTs that reached the store (failed ones included).
    lists: u64,
    /// Bytes ever put (an overwrite counts its new size).
    put_bytes: u64,
    list_fail: u32,
    /// LISTs that failed because a scheduled failure took them.
    lists_failed: u64,
    /// The footer of a segment as it was when it was put (a segment is
    /// immutable, so this is what a GET of its footer would answer).
    footers: BTreeMap<String, FooterBody>,
}

/// The bucket of a test.
#[derive(Default)]
pub struct FaultStore {
    inner: Mutex<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl FaultStore {
    /// An empty bucket.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Puts an object (a create or an overwrite).
    pub fn put(&self, key: &str, size: u64) {
        let mut g = lock(&self.inner);
        g.put_bytes += size;
        // A new object under the name has no footer unless `put_segment`
        // gives one.
        g.footers.remove(key);
        g.objects.insert(key.to_owned(), size);
    }

    /// Puts a segment with its footer (what a ranged GET of the footer
    /// returns).
    pub fn put_segment(&self, key: &str, size: u64, footer: FooterBody) {
        self.put(key, size);
        lock(&self.inner).footers.insert(key.to_owned(), footer);
    }

    /// The footer of the segment `key` if the bucket holds it and knows its
    /// footer.
    pub fn footer_of(&self, key: &str) -> Option<FooterBody> {
        let g = lock(&self.inner);
        if g.objects.contains_key(key) {
            g.footers.get(key).cloned()
        } else {
            None
        }
    }

    /// Bytes ever put into the bucket.
    pub fn put_bytes(&self) -> u64 {
        lock(&self.inner).put_bytes
    }

    /// LISTs that reached the store.
    pub fn lists(&self) -> u64 {
        lock(&self.inner).lists
    }

    pub fn has(&self, key: &str) -> bool {
        lock(&self.inner).objects.contains_key(key)
    }

    pub fn size_of(&self, key: &str) -> Option<u64> {
        lock(&self.inner).objects.get(key).copied()
    }

    /// Every key, ascending.
    pub fn keys(&self) -> BTreeSet<String> {
        lock(&self.inner).objects.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        lock(&self.inner).objects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes a key with no fault and no log (a test's own cleanup).
    pub fn remove(&self, key: &str) -> bool {
        lock(&self.inner).objects.remove(key).is_some()
    }

    /// The next DELETE of `key` (any key with `None`) meets `fault`.
    pub fn script_delete(&self, key: Option<&str>, fault: Fault) {
        lock(&self.inner)
            .script
            .push_back((key.map(str::to_owned), fault));
    }

    /// Scripted faults not met yet.
    pub fn pending_faults(&self) -> usize {
        lock(&self.inner).script.len()
    }

    /// One DELETE as the bucket sees it.
    pub fn delete(&self, key: &str) -> Deleted {
        let mut g = lock(&self.inner);
        let at = g
            .script
            .iter()
            .position(|(k, _)| k.as_deref().is_none_or(|k| k == key));
        let fault = at.and_then(|i| g.script.remove(i)).map(|(_, f)| f);
        if let Some(f) = fault {
            let i = match f {
                Fault::Status => 0,
                Fault::Timeout => 1,
                Fault::AppliedThen => 2,
                Fault::Hold => 3,
            };
            g.tally[i] += 1;
        }
        let out = match fault {
            Some(Fault::Status | Fault::Timeout) => Deleted::Ambiguous,
            Some(Fault::AppliedThen) => {
                if g.objects.remove(key).is_some() {
                    g.applied.push(key.to_owned());
                }
                Deleted::Ambiguous
            }
            Some(Fault::Hold) => {
                g.held.push(key.to_owned());
                Deleted::Ambiguous
            }
            None => {
                if g.objects.remove(key).is_some() {
                    g.applied.push(key.to_owned());
                    Deleted::Applied
                } else {
                    Deleted::Missing
                }
            }
        };
        g.log.push((key.to_owned(), out));
        out
    }

    /// DELETEs on the wire that have not landed.
    pub fn held(&self) -> Vec<String> {
        lock(&self.inner).held.clone()
    }

    /// The held DELETEs land now, in the order they were sent. Returns the
    /// keys that were there and are gone.
    pub fn release_held(&self) -> Vec<String> {
        let mut g = lock(&self.inner);
        let held = std::mem::take(&mut g.held);
        let gone: Vec<String> = held
            .into_iter()
            .filter(|k| g.objects.remove(k).is_some())
            .collect();
        g.applied.extend(gone.iter().cloned());
        gone
    }

    /// Scripted faults met so far: Status, Timeout, AppliedThen, Hold.
    pub fn fault_tally(&self) -> [u64; 4] {
        lock(&self.inner).tally
    }

    /// Every key a DELETE removed from the bucket, in order.
    pub fn applied_deletes(&self) -> Vec<String> {
        lock(&self.inner).applied.clone()
    }

    /// The bytes the bucket holds.
    pub fn bytes(&self) -> u64 {
        lock(&self.inner).objects.values().sum()
    }

    /// Every DELETE that reached the store.
    pub fn deletes(&self) -> Vec<(String, Deleted)> {
        lock(&self.inner).log.clone()
    }

    /// `n` more LISTs fail (added to the ones scheduled and not met).
    pub fn fail_lists(&self, n: u32) {
        let mut g = lock(&self.inner);
        g.list_fail = g.list_fail.saturating_add(n);
    }

    /// Scheduled LIST failures not met yet.
    pub fn pending_list_failures(&self) -> u32 {
        lock(&self.inner).list_fail
    }

    /// LISTs that failed (a scheduled failure met a LIST), not the ones that
    /// were only scheduled.
    pub fn lists_failed(&self) -> u64 {
        lock(&self.inner).lists_failed
    }

    /// One LIST of `prefix`: `None` when it fails.
    pub fn list(&self, prefix: &str) -> Option<Vec<String>> {
        let mut g = lock(&self.inner);
        g.lists += 1;
        if g.list_fail > 0 {
            g.list_fail -= 1;
            g.lists_failed += 1;
            return None;
        }
        Some(
            g.objects
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect(),
        )
    }
}
