//! Renewal: one step ([`Authority::renew_once`]) and the thread that runs it
//! ([`Renewer`]).
//!
//! Every attempt seals **fresh** bytes and records `{bytes, sent}` (the
//! monotonic time before the wall clock was read and before the request left).
//! A read-back is "ours" only when it is byte-equal to a record, and any
//! extension of the validity uses the `sent` of the record that matched (the
//! earliest if two are equal), never the time of a later retry.
//!
//! | `put_cas` | effect |
//! |---|---|
//! | `Won` | version adopted, `valid_until = max(old, sent + ttl - allowance)` when the body's deadline was newer than the last one |
//! | `Lost` (412) | read: a record's bytes -> as `Won` with that record; the version we sent with `If-Match` again -> a stale or lagging read, no evidence, retry; anything else -> `Fenced` |
//! | `Missing` (404) | `Fenced`, error-level alarm |
//! | transient error | the same read-back; a failed read changes nothing and the validity runs down |
//! | other error (403) | not evidence: warn, retry |
//!
//! When `state/lease-own` has no room left for the attempt (see
//! [`own`](super::own)), nothing is sent and the step is the read-back alone. A
//! read that shows one of the attempts adopts it and frees the rest. A read
//! that shows the last confirmed body frees nothing: the owner then fences
//! itself by grace.
//!
//! A success is applied only if the owner is not latched and its grace has
//! not ended when the response is processed: a late success never revives.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use bytes::Bytes;
use lunix_format::lease::Lease;
use lunix_format::TimeMs;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::Error;
use lunix_s3::{is_transient, CasOutcome, Expect, Version};

use super::own::OwnEntry;
use super::state::{lock, ms, Authority, Cause, Sent, Shared};
use super::LEASE_GET_CAP;

/// The longest the [`Renewer`] sleeps between looks at its stop flag and at
/// the clocks: the latency of [`Renewer::stop`] on the system clock.
pub const STOP_SLICE: Duration = Duration::from_secs(1);

/// How far the wall clock may run ahead of the monotonic clock between two
/// slices before the renewer treats it as a pause or a step and renews at
/// once. A false trigger is an early renewal.
pub const JUMP_SLACK: Duration = Duration::from_secs(2);

/// What one renewal step did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RenewOutcome {
    /// Our body is in the object; the version is adopted.
    Renewed,
    /// Nothing changed and no evidence either way (a failed read, a refused
    /// request, a stale read): try again.
    Retry,
    /// Superseded, or the lease is gone, or the grace ran out: terminal.
    Fenced,
}

impl Authority {
    /// One renewal: the caller (the [`Renewer`]) calls it when due. Calls are
    /// serialised (a renewal mutex is held for the whole step), and each call
    /// judges the record it sealed itself.
    ///
    /// Never holds the writer mutex across a network call.
    pub fn renew_once(&self) -> RenewOutcome {
        let s = &*self.0;
        let _one_at_a_time = lock(&s.renew_lock);
        if s.is_latched() {
            return RenewOutcome::Fenced;
        }
        let (version, last_deadline) = {
            let w = lock(&s.writer);
            (w.version.clone(), w.last_deadline)
        };
        // Monotonic before wall: the validity never outlives the deadline.
        let sent = s.clock.monotonic();
        let wall = s.clock.now();
        let want = TimeMs(wall.0.saturating_add(ms(s.cfg.ttl)));
        let extends = want > last_deadline;
        let deadline = if extends { want } else { last_deadline };
        if !extends {
            tracing::warn!(
                epoch = s.epoch.0,
                "the wall clock stepped back: the renewal does not extend the validity"
            );
        }
        let body = Lease {
            released: false,
            epoch: s.epoch,
            deadline,
            host: s.me.host.clone(),
            cluster: s.me.cluster.clone(),
            transferred_to: None,
        };
        let bytes = match s.codec.seal_lease(&body) {
            Ok(b) => Bytes::from(b),
            Err(e) => {
                tracing::warn!(error = %e, "renewal: the lease does not seal");
                return self.failed();
            }
        };
        let mine = Sent {
            bytes: bytes.clone(),
            sent,
            deadline,
            extends,
        };
        let record = {
            let mut w = lock(&s.writer);
            if s.is_latched() {
                return RenewOutcome::Fenced;
            }
            let protected: Vec<OwnEntry> = std::iter::once(w.confirmed)
                .chain(w.pending.iter().map(|r| OwnEntry::of(s.epoch.0, &r.bytes)))
                .collect();
            if w.record.push(OwnEntry::of(s.epoch.0, &bytes), &protected) {
                w.pending.push(mine.clone());
                Some(w.record.clone())
            } else {
                None
            }
        };
        let Some(record) = record else {
            tracing::warn!(
                epoch = s.epoch.0,
                "state/lease-own has no room for another attempt: nothing sent, reading the lease"
            );
            return self.settle(&version);
        };
        // Durable before the CAS, as for every lease CAS (G6): without the
        // record nothing is sent.
        if let Err(e) = s.own.store(&record) {
            tracing::warn!(error = %e, "renewal: state/lease-own could not be written; nothing sent");
            lock(&s.writer).pending.pop();
            return self.failed();
        }
        let r = s
            .backend
            .put_cas(&s.key, bytes, Expect::Version(version.clone()));
        lunix_iface::crashpoint!("lease.renew.after_cas");
        if let Err(e) = s.points.hit("lease.renew.after_cas") {
            tracing::warn!(error = %e, "renewal aborted at lease.renew.after_cas");
            return RenewOutcome::Retry;
        }
        match r {
            Ok(CasOutcome::Won(v)) => {
                // The earliest send of these bytes (equal bytes from an
                // earlier attempt are the same object).
                let rec = {
                    let w = lock(&s.writer);
                    w.pending
                        .iter()
                        .filter(|r| r.bytes == mine.bytes)
                        .min_by_key(|r| r.sent)
                        .cloned()
                        .unwrap_or(mine)
                };
                self.apply(&rec, v)
            }
            Ok(CasOutcome::Lost) => self.settle(&version),
            Ok(CasOutcome::Missing) => {
                s.latch(Cause::Missing);
                RenewOutcome::Fenced
            }
            Err(e) if is_transient(&e) => self.settle(&version),
            Err(e) => {
                tracing::warn!(error = %e, "renewal refused: not evidence, retrying");
                self.failed()
            }
        }
    }

    fn failed(&self) -> RenewOutcome {
        self.0.renewal_failures.fetch_add(1, Ordering::SeqCst);
        RenewOutcome::Retry
    }

    /// Reads the object and decides by bytes whether one of our attempts is in it.
    fn settle(&self, sent_version: &Version) -> RenewOutcome {
        let s = &*self.0;
        match s.backend.get(&s.key, LEASE_GET_CAP) {
            Ok(g) => {
                let rec = {
                    let w = lock(&s.writer);
                    w.pending
                        .iter()
                        .filter(|r| r.bytes == g.body)
                        .min_by_key(|r| r.sent)
                        .cloned()
                };
                if let Some(rec) = rec {
                    return self.apply(&rec, g.version);
                }
                if &g.version == sent_version {
                    // The object is the version we swapped from: a stale or
                    // lagging read, or our write did not apply. No evidence.
                    return self.failed();
                }
                let observed = s.codec.open_lease(&g.body).ok();
                // An older body than the one we confirmed (a lagging read, two
                // versions back) is no evidence, and nothing extends: a lease
                // epoch below ours (epochs only rise), or bytes this node
                // recorded before sending (identity is bytes, never fields: a
                // twin of the same host name may hold our epoch).
                let older_own = lock(&s.writer).record.holds(&g.body);
                if older_own || observed.as_ref().is_some_and(|l| l.epoch < s.epoch) {
                    return self.failed();
                }
                let observed = observed.map(|l| l.epoch.0);
                tracing::error!(
                    epoch = s.epoch.0,
                    observed_epoch = observed,
                    "the lease holds a body we did not write: fenced"
                );
                s.latch(Cause::Lost);
                RenewOutcome::Fenced
            }
            Err(Error::NotFound { .. }) => {
                s.latch(Cause::Missing);
                RenewOutcome::Fenced
            }
            Err(e) => {
                tracing::warn!(error = %e, "renewal read-back failed: retrying");
                self.failed()
            }
        }
    }

    /// Adopts `version` as ours: the object holds `rec`'s bytes.
    fn apply(&self, rec: &Sent, version: Version) -> RenewOutcome {
        let s = &*self.0;
        let mut w = lock(&s.writer);
        if s.is_latched() {
            return RenewOutcome::Fenced;
        }
        let now = s.clock.monotonic();
        if now >= s.raw_valid_until().saturating_add(s.cfg.fence_grace) {
            s.latch(Cause::Grace);
            return RenewOutcome::Fenced;
        }
        w.version = version;
        w.confirmed = OwnEntry::of(s.epoch.0, &rec.bytes);
        w.pending.clear();
        if rec.extends {
            s.raise_valid(rec.sent.saturating_add(s.cfg.validity()));
            w.last_sent = w.last_sent.max(rec.sent);
        }
        w.last_deadline = w.last_deadline.max(rec.deadline);
        drop(w);
        s.renewals.fetch_add(1, Ordering::SeqCst);
        RenewOutcome::Renewed
    }

    /// Starts the renewal thread (call it as soon as `acquire` returns). The
    /// thread holds only a weak reference, but dropping the last `Authority`
    /// joins it: with a manual clock that blocks until the clock is advanced
    /// (call [`stop_renewer`](Self::stop_renewer) first).
    ///
    /// # Errors
    /// `Io` when the thread cannot be spawned; `Busy` when one runs.
    pub fn start_renewer(&self) -> Result<(), Error> {
        let mut slot = lock(&self.0.renewer);
        if slot.is_some() {
            return Err(Error::Busy {
                what: "lease renewer",
            });
        }
        *slot = Some(Renewer::spawn(&self.0)?);
        Ok(())
    }

    /// Stops and joins the renewal thread (a no-op when none runs). With a
    /// manual clock the thread sleeps on virtual time: advance it by
    /// [`STOP_SLICE`] or it never sees the flag.
    pub fn stop_renewer(&self) {
        let r = lock(&self.0.renewer).take();
        if let Some(r) = r {
            r.stop();
        }
    }
}

/// The owned renewal thread.
#[derive(Debug)]
pub struct Renewer {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Renewer {
    pub(crate) fn spawn(shared: &Arc<Shared>) -> Result<Self, Error> {
        let stop = Arc::new(AtomicBool::new(false));
        let weak = Arc::downgrade(shared);
        let clock = shared.clock.clone();
        let flag = stop.clone();
        let handle = std::thread::Builder::new()
            .name("lunix-lease-renew".to_owned())
            .spawn(move || run(&weak, &*clock, &flag))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// Tells the thread to stop and waits for it.
    pub fn stop(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            // The thread itself may hold the last reference when it drops this.
            if h.thread().id() == std::thread::current().id() {
                return;
            }
            if h.join().is_err() {
                tracing::error!("the lease renewer panicked");
            }
        }
    }
}

impl Drop for Renewer {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn state_of(a: &Authority) -> FenceState {
    a.fence()
}

fn run(weak: &Weak<Shared>, clock: &dyn lunix_iface::clock::Clock, stop: &AtomicBool) {
    let mut last_mono = clock.monotonic();
    let mut last_wall = clock.now();
    let mut next_due = last_mono;
    let mut last_state: Option<FenceState> = None;
    while !stop.load(Ordering::SeqCst) {
        let Some(shared) = weak.upgrade() else {
            return;
        };
        let a = Authority(shared);
        let mono = clock.monotonic();
        let wall = clock.now();
        let dm = mono.saturating_sub(last_mono);
        let dw = Duration::from_millis(wall.0.saturating_sub(last_wall.0));
        (last_mono, last_wall) = (mono, wall);
        let mut due = mono >= next_due;
        if dw > dm.saturating_add(JUMP_SLACK) {
            // The wall clock ran ahead: a paused guest, or a clock step.
            let ahead = dw.saturating_sub(dm);
            tracing::warn!(
                ?ahead,
                "wall clock ran ahead of the monotonic clock: renewing now"
            );
            a.note_wall_jump(ahead);
            due = true;
        }
        let state = state_of(&a);
        if last_state != Some(state) {
            if last_state.is_some() {
                a.0.wake();
            }
            last_state = Some(state);
        }
        if state.is_fenced() {
            return;
        }
        if due {
            let began = clock.monotonic();
            match a.renew_once() {
                RenewOutcome::Renewed => {
                    // From the send of the body that now stands, which may be an
                    // earlier attempt than this one.
                    next_due = a
                        .last_sent()
                        .min(began)
                        .saturating_add(a.0.cfg.renew)
                        .max(began.saturating_add(a.0.cfg.poll()));
                }
                RenewOutcome::Retry => {
                    next_due = clock.monotonic().saturating_add(a.0.cfg.poll());
                }
                RenewOutcome::Fenced => {
                    a.0.wake();
                    return;
                }
            }
            if state_of(&a) != last_state.unwrap_or(state) {
                a.0.wake();
                last_state = Some(state_of(&a));
            }
            continue;
        }
        let nap = next_due.saturating_sub(mono).min(STOP_SLICE);
        drop(a);
        clock.sleep(nap);
    }
}
