//! P2: the upload workers. Blocking loops on the `Backend` façade; the
//! client's AIMD window, byte cap and share limiter are the real governors.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use lunix_gc::remote::ports::ObjHead;
use lunix_iface::{Error, ErrorKind};
use lunix_s3::{is_stopped, is_transient, Created};

use super::deps::{file_backed, ObjRef};
use super::{
    lock, Class, Halt, HeadEntry, HeadState, RepairEntry, RepairState, Shared, StopReason, Task,
    BELL_TIMEOUT, REPAIR_CONCURRENCY, S_BACKLOG, S_LIVE,
};

/// What a queued or running task counts against the dispatcher's byte budget:
/// nothing for a file-backed one, which would otherwise hold back every later
/// commit for as long as its upload takes.
pub(crate) fn dispatch_charge(len: u64) -> u64 {
    if file_backed(len) {
        0
    } else {
        len
    }
}

/// What a running task can hold in memory: a file-backed body is read part by
/// part, at most `part_concurrency` at a time.
fn memory_charge(len: u64, part_size: u64, part_concurrency: usize) -> u64 {
    if file_backed(len) {
        let parts = u64::try_from(part_concurrency).unwrap_or(u64::MAX);
        len.min(part_size.saturating_mul(parts))
    } else {
        len
    }
}

/// The first queued task there is room for: a file-backed one when none runs;
/// another one in queue order, when it fits the budget or runs alone.
fn next_task(core: &super::Core, budget: u64) -> Option<usize> {
    let mut small_waits = false;
    core.tasks.iter().position(|t| {
        if file_backed(t.len) {
            core.reading_file == 0
        } else if small_waits {
            false
        } else {
            let fits = core.reading == 0 || core.reading.saturating_add(t.len) <= budget;
            small_waits = !fits;
            fits
        }
    })
}

/// Work of the lower class: a repair or a HEAD the collector asked for.
enum Repair {
    Put(ObjRef, RepairEntry),
    Head(ObjRef, HeadEntry),
}

pub(crate) fn run(sh: Arc<Shared>) {
    loop {
        if sh.stop.load(Ordering::SeqCst) || sh.dead.load(Ordering::SeqCst) {
            return;
        }
        let mut repair = None;
        let task = {
            let mut core = lock(&sh.core);
            let next = next_task(&core, sh.cfg.inflight_budget);
            match next.and_then(|i| core.tasks.remove(i)) {
                Some(t) => {
                    let held = charge_of(&sh, t.len);
                    if file_backed(t.len) {
                        core.reading_file = held;
                    } else {
                        core.reading = core.reading.saturating_add(held);
                    }
                    let total = core.reading.saturating_add(core.reading_file);
                    sh.c.reading_max.fetch_max(total, Ordering::SeqCst);
                    Some(t)
                }
                None => {
                    // Lower priority than any upload, and never a wait: a task
                    // not due yet is skipped, not slept on (S1).
                    // A queued file-backed task waits for the running one,
                    // for hours perhaps: it holds no repair back.
                    if core.tasks.iter().all(|t| file_backed(t.len)) {
                        repair = next_repair(&sh, &mut core);
                    }
                    if repair.is_none() {
                        let _ = sh
                            .bell
                            .wait_timeout(core, BELL_TIMEOUT)
                            .unwrap_or_else(|p| p.into_inner());
                    }
                    None
                }
            }
        };
        if let Some(work) = repair {
            let outcome = run_repair(&sh, work);
            sh.bell.notify_all();
            if let Err(Halt::Dead | Halt::Shutdown) = outcome {
                return;
            }
            continue;
        }
        let Some(t) = task else { continue };
        let outcome = upload(&sh, t);
        let mut core = lock(&sh.core);
        if file_backed(t.len) {
            core.reading_file = 0;
        } else {
            core.reading = core.reading.saturating_sub(charge_of(&sh, t.len));
        }
        if core.gen == t.gen {
            core.inflight.remove(&t.obj);
            core.inflight_bytes = core.inflight_bytes.saturating_sub(dispatch_charge(t.len));
            if outcome.is_ok() {
                core.present.insert(t.obj);
            }
        }
        drop(core);
        sh.bell.notify_all();
        if let Err(Halt::Dead | Halt::Shutdown) = outcome {
            return;
        }
    }
}

fn charge_of(sh: &Shared, len: u64) -> u64 {
    let c = sh.d.backend.asynch().config();
    memory_charge(len, c.part_size, c.part_concurrency)
}

/// The next due repair-class request, marked running, if the publisher can
/// run requests now and fewer than [`REPAIR_CONCURRENCY`] (or the workers
/// there are) run already.
fn next_repair(sh: &Shared, core: &mut super::Core) -> Option<Repair> {
    let cap = REPAIR_CONCURRENCY.min(sh.cfg.workers.max(1));
    if core.repair_running >= cap
        || sh.halted().is_some()
        || !matches!(sh.state_u8(), S_BACKLOG | S_LIVE)
    {
        return None;
    }
    let now = sh.d.clock.monotonic();
    let core_gen = core.gen;
    let head = core
        .head_asks
        .iter()
        .find(|(_, e)| e.state == HeadState::Queued && e.core_gen == core_gen && e.due <= now)
        .map(|(o, e)| (*o, *e));
    if let Some((obj, mut e)) = head {
        e.state = HeadState::Running;
        core.head_asks.insert(obj, e);
        core.repair_running += 1;
        return Some(Repair::Head(obj, e));
    }
    let put = core
        .repairs
        .iter()
        .find(|(_, e)| e.state == RepairState::Queued && e.core_gen == core_gen && e.due <= now)
        .map(|(o, e)| (*o, *e));
    if let Some((obj, mut e)) = put {
        e.state = RepairState::Running;
        core.repairs.insert(obj, e);
        core.repair_running += 1;
        return Some(Repair::Put(obj, e));
    }
    None
}

/// What one repair attempt came to.
enum Step {
    /// On the bucket with the local size, confirmed by a HEAD.
    Done,
    /// Cannot be repaired; publication stopped.
    Lost,
    /// A request failed in a way worth another try: due again later.
    Retry,
}

fn run_repair(sh: &Shared, work: Repair) -> Result<(), Halt> {
    match work {
        Repair::Head(obj, e) => {
            let answer = head_of(sh, obj);
            let mut core = lock(&sh.core);
            core.repair_running = core.repair_running.saturating_sub(1);
            if core.gen == e.core_gen {
                match &answer {
                    Ok(a) => {
                        core.head_asks.insert(
                            obj,
                            HeadEntry {
                                state: HeadState::Answered(*a),
                                ..e
                            },
                        );
                    }
                    // Fenced, stopped or reset: no answer; asked again.
                    Err(_) => {
                        core.head_asks.remove(&obj);
                    }
                }
            }
            answer.map(|_| ())
        }
        Repair::Put(obj, e) => {
            let outcome = repair_one(sh, obj, e.core_gen);
            let now = sh.d.clock.monotonic();
            let mut core = lock(&sh.core);
            core.repair_running = core.repair_running.saturating_sub(1);
            let current = core.gen == e.core_gen
                && core
                    .repairs
                    .get(&obj)
                    .is_some_and(|c| c.gen == e.gen && c.core_gen == e.core_gen);
            if current {
                match &outcome {
                    Ok(Step::Done) => {
                        if let Some(c) = core.repairs.get_mut(&obj) {
                            c.state = RepairState::Done;
                        }
                        // Once per tenure (R4): a later FULL does not PUT it
                        // again. The collector's next generation revokes it.
                        core.present.insert(obj);
                        sh.c.repairs_done.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(Step::Lost) => {
                        if let Some(c) = core.repairs.get_mut(&obj) {
                            c.state = RepairState::Lost;
                        }
                        sh.c.repairs_lost.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(Step::Retry) => {
                        let wait = sh.backoff_len(e.attempt);
                        if let Some(c) = core.repairs.get_mut(&obj) {
                            c.state = RepairState::Queued;
                            c.attempt = c.attempt.saturating_add(1);
                            c.due = now.saturating_add(wait);
                        }
                    }
                    // Fenced, raced, dead: nothing was concluded; the
                    // collector asks again once the publisher runs.
                    Err(_) => {
                        core.repairs.remove(&obj);
                    }
                }
            }
            outcome.map(|_| ())
        }
    }
}

/// One HEAD for the collector, behind the same fence gate as every request.
fn head_of(sh: &Shared, obj: ObjRef) -> Result<ObjHead, Halt> {
    let permit = sh.permit(Class::Object)?;
    sh.c.head_checks.fetch_add(1, Ordering::SeqCst);
    Ok(match sh.net.head(permit, obj) {
        Ok(Some(size)) => ObjHead::Present(size),
        Ok(None) => ObjHead::Absent,
        Err(e) => {
            tracing::debug!(key = key_of(obj), error = %e, "the HEAD of a referenced object failed");
            ObjHead::Failed
        }
    })
}

/// R2: HEAD, a create-only PUT only if the object is absent and the local
/// copy verifies whole, HEAD again. Only "200 with the local size" is
/// success; another size under the same id stops publication. Every request
/// takes a permit, so none starts after the lease is lost or the fence passed
/// (I-R2).
fn repair_one(sh: &Shared, obj: ObjRef, core_gen: u64) -> Result<Step, Halt> {
    let key = key_of(obj);
    let len = match sh.d.local.len(obj) {
        Ok(l) => Some(l),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) if retryable(&e) => return Ok(Step::Retry),
        Err(e) => return Err(sh.stop_with(StopReason::Local(format!("stat: {e}")))),
    };
    let permit = sh.permit(Class::Object)?;
    sh.c.head_checks.fetch_add(1, Ordering::SeqCst);
    match sh.net.head(permit, obj) {
        Ok(Some(size)) => {
            return match len {
                Some(l) if l != size => Ok(lose(
                    sh,
                    StopReason::SizeMismatch {
                        key,
                        local: l,
                        remote: size,
                    },
                )),
                _ => Ok(Step::Done),
            };
        }
        Ok(None) => {}
        Err(e) if retryable(&e) => {
            count_retry(sh, &e);
            return Ok(Step::Retry);
        }
        Err(e) => return Err(sh.stop_with(StopReason::Local(format!("head: {e}")))),
    }
    // Absent from the bucket: the local copy is the last one. It must verify
    // whole before it goes up: the PUT is create-only, a bad body would stay.
    let Some(len) = len else {
        return Ok(lost(sh, key));
    };
    let check = Arc::clone(&lock(&sh.verify));
    match check.verify(obj) {
        Ok(()) => {}
        // Only a copy that is gone or does not verify is lost (S4); a closed
        // store, a busy one or an unsupported check says nothing about the
        // copy: tried again, never a halt.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::NotFound | ErrorKind::Corrupt | ErrorKind::Auth
            ) =>
        {
            return Ok(lost(sh, key));
        }
        Err(_) => return Ok(Step::Retry),
    }
    let local = match sh.d.local.open(obj) {
        Ok(l) if l.len() == len => l,
        Ok(_) => {
            return Err(sh.stop_with(StopReason::Local(format!("{key} changed size on disk"))));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(lost(sh, key)),
        Err(e) if retryable(&e) => return Ok(Step::Retry),
        Err(e) => return Err(sh.stop_with(StopReason::Local(format!("open: {e}")))),
    };
    point!(sh, "sync.repair.before_put")?;
    let permit = sh.permit(Class::Object)?;
    let stop = || sh.upload_must_stop(core_gen);
    match sh.net.put_object(permit, obj, local, &stop) {
        Ok(Created::Created) => {
            sh.c.repair_puts.fetch_add(1, Ordering::SeqCst);
            tracing::info!(
                key,
                "gc_repair_put: a referenced object was put back from its local copy"
            );
            let events = Arc::clone(&lock(&sh.repair_events));
            events.put(&key);
        }
        Ok(Created::Exists { size }) if size == len => {}
        Ok(Created::Exists { size }) => {
            return Ok(lose(
                sh,
                StopReason::SizeMismatch {
                    key,
                    local: len,
                    remote: size,
                },
            ));
        }
        // Stopped by the gate, not failed: the next attempt looks first.
        Err(e) if is_stopped(&e) => return Ok(Step::Retry),
        // An ambiguous PUT may have landed: the next attempt looks first.
        Err(e) if retryable(&e) => {
            count_retry(sh, &e);
            return Ok(Step::Retry);
        }
        Err(e) => return Err(sh.stop_with(StopReason::Local(format!("put: {e}")))),
    }
    point!(sh, "sync.repair.after_put")?;
    let permit = sh.permit(Class::Object)?;
    sh.c.head_checks.fetch_add(1, Ordering::SeqCst);
    match sh.net.head(permit, obj) {
        Ok(Some(size)) if size == len => {
            point!(sh, "sync.repair.after_head")?;
            Ok(Step::Done)
        }
        Ok(Some(size)) => Ok(lose(
            sh,
            StopReason::SizeMismatch {
                key,
                local: len,
                remote: size,
            },
        )),
        Ok(None) => Ok(Step::Retry),
        Err(e) if retryable(&e) => {
            count_retry(sh, &e);
            Ok(Step::Retry)
        }
        Err(e) => Err(sh.stop_with(StopReason::Local(format!("head: {e}")))),
    }
}

/// The object is referenced, gone from the bucket and has no local copy that
/// verifies: a loud halt, never a silent skip.
fn lost(sh: &Shared, key: String) -> Step {
    tracing::error!(%key, "gc_repair_lost: a referenced object has no copy left to put back");
    lose(sh, StopReason::ReferencedObjectLost { key })
}

/// The repair cannot go on: publication stops with `reason` and the object is
/// `Lost` for the collector.
fn lose(sh: &Shared, reason: StopReason) -> Step {
    // Told before the stop: the audit line names the object whatever halts.
    let lost_key = match &reason {
        StopReason::ReferencedObjectLost { key } | StopReason::SizeMismatch { key, .. } => {
            Some(key.clone())
        }
        _ => None,
    };
    if let Some(key) = lost_key {
        let events = Arc::clone(&lock(&sh.repair_events));
        events.lost(&key);
    }
    // The halt it returns is the stop itself: the caller answers `Lost`.
    let _stopped = sh.stop_with(reason);
    Step::Lost
}

fn retryable(e: &Error) -> bool {
    is_transient(e)
        || matches!(
            e.kind(),
            ErrorKind::Refused | ErrorKind::Io | ErrorKind::Busy
        )
}

fn count_retry(sh: &Shared, e: &Error) {
    if e.kind() == ErrorKind::Refused {
        sh.c.retries_refused.fetch_add(1, Ordering::SeqCst);
    } else {
        sh.c.retries_transient.fetch_add(1, Ordering::SeqCst);
    }
}

fn key_of(obj: ObjRef) -> String {
    obj.key().unwrap_or_default()
}

/// Uploads one object until it is on the bucket with the local size.
fn upload(sh: &Shared, t: Task) -> Result<(), Halt> {
    let mut head_first = t.head_first;
    let mut attempt = 0u32;
    loop {
        if lock(&sh.core).gen != t.gen {
            return Err(Halt::Idle);
        }
        if head_first {
            let permit = sh.permit(Class::Object)?;
            sh.c.head_checks.fetch_add(1, Ordering::SeqCst);
            match sh.net.head(permit, t.obj) {
                Ok(Some(size)) if size == t.len => {
                    sh.c.objects_exists_ok.fetch_add(1, Ordering::SeqCst);
                    return finish(sh, t);
                }
                Ok(Some(size)) => {
                    return Err(sh.stop_with(StopReason::SizeMismatch {
                        key: key_of(t.obj),
                        local: t.len,
                        remote: size,
                    }));
                }
                Ok(None) => head_first = false,
                Err(e) if retryable(&e) => {
                    count_retry(sh, &e);
                    sh.backoff(attempt);
                    attempt = attempt.saturating_add(1);
                    continue;
                }
                Err(e) => return Err(sh.stop_with(StopReason::Local(format!("head: {e}")))),
            }
        }
        let local = match sh.d.local.open(t.obj) {
            Ok(l) => l,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(sh.stop_with(StopReason::LocalObjectMissing { key: key_of(t.obj) }));
            }
            Err(e) if retryable(&e) => {
                sh.backoff(attempt);
                attempt = attempt.saturating_add(1);
                continue;
            }
            Err(e) => return Err(sh.stop_with(StopReason::Local(format!("open: {e}")))),
        };
        if local.len() != t.len {
            return Err(sh.stop_with(StopReason::Local(format!(
                "{} changed size on disk",
                key_of(t.obj)
            ))));
        }
        let permit = sh.permit(Class::Object)?;
        let stop = || sh.upload_must_stop(t.gen);
        match sh.net.put_object(permit, t.obj, local, &stop) {
            Ok(Created::Created) => {
                sh.c.objects_put.fetch_add(1, Ordering::SeqCst);
                return finish(sh, t);
            }
            Ok(Created::Exists { size }) if size == t.len => {
                sh.c.objects_exists_ok.fetch_add(1, Ordering::SeqCst);
                return finish(sh, t);
            }
            Ok(Created::Exists { size }) => {
                return Err(sh.stop_with(StopReason::SizeMismatch {
                    key: key_of(t.obj),
                    local: t.len,
                    remote: size,
                }));
            }
            // Stopped by the gate, not failed: the loop top and the next
            // permit say whether to halt or wait; HEAD first either way.
            Err(e) if is_stopped(&e) => head_first = true,
            Err(e) if retryable(&e) => {
                count_retry(sh, &e);
                // An ambiguous PUT may have landed: look before sending again.
                head_first = true;
                sh.backoff(attempt);
                attempt = attempt.saturating_add(1);
            }
            Err(e) => return Err(sh.stop_with(StopReason::Local(format!("put: {e}")))),
        }
    }
}

fn finish(sh: &Shared, t: Task) -> Result<(), Halt> {
    match t.obj {
        ObjRef::Segment(_) => point!(sh, "sync.upload.after_segment"),
        ObjRef::MapPack(_) => point!(sh, "sync.upload.after_pack"),
        ObjRef::IndexRun(_) => point!(sh, "sync.upload.after_run"),
        ObjRef::Evidence(_) => Ok(()),
    }
}
