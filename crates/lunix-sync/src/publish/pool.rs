//! P2: the upload workers. Blocking loops on the `Backend` façade; the
//! client's AIMD window, byte cap and share limiter are the real governors.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use lunix_iface::{Error, ErrorKind};
use lunix_s3::{is_transient, Created};

use super::deps::ObjRef;
use super::{lock, Class, Halt, Shared, StopReason, Task, BELL_TIMEOUT};

pub(crate) fn run(sh: Arc<Shared>) {
    loop {
        if sh.stop.load(Ordering::SeqCst) || sh.dead.load(Ordering::SeqCst) {
            return;
        }
        let task = {
            let mut core = lock(&sh.core);
            let fits = core.tasks.front().is_some_and(|t| {
                core.reading == 0 || core.reading.saturating_add(t.len) <= sh.cfg.inflight_budget
            });
            match if fits { core.tasks.pop_front() } else { None } {
                Some(t) => {
                    core.reading = core.reading.saturating_add(t.len);
                    sh.c.reading_max.fetch_max(core.reading, Ordering::SeqCst);
                    Some(t)
                }
                None => {
                    let _ = sh
                        .bell
                        .wait_timeout(core, BELL_TIMEOUT)
                        .unwrap_or_else(|p| p.into_inner());
                    None
                }
            }
        };
        let Some(t) = task else { continue };
        let outcome = upload(&sh, t);
        let mut core = lock(&sh.core);
        core.reading = core.reading.saturating_sub(t.len);
        if core.gen == t.gen {
            core.inflight.remove(&t.obj);
            core.inflight_bytes = core.inflight_bytes.saturating_sub(t.len);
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
        match sh.net.put_object(permit, t.obj, local) {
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
