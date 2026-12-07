//! P4 (the advisory `head`) and P6 (`gc/<pass>` evidence): best effort, on
//! their own threads, only once the EPOCH is confirmed (I12).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use lunix_format::CommitSeq;
use lunix_iface::ErrorKind;
use lunix_s3::Created;

use super::deps::ObjRef;
use super::{lock, Class, Halt, Shared, BELL_TIMEOUT, EVIDENCE_PER_SEC, HEAD_MIN_GAP, S_LIVE};

fn wait(sh: &Shared) {
    let core = lock(&sh.core);
    let _ = sh
        .bell
        .wait_timeout(core, BELL_TIMEOUT)
        .unwrap_or_else(|p| p.into_inner());
}

fn quit(sh: &Shared) -> bool {
    matches!(sh.halted(), Some(Halt::Dead | Halt::Shutdown))
}

/// P4: at most one `head` PUT per second, the newest target, errors counted
/// and dropped. A failing or slow `head` never touches a commit PUT.
pub(crate) fn head_loop(sh: Arc<Shared>) {
    let mut sent = 0u64;
    let mut last: Option<Duration> = None;
    loop {
        if quit(&sh) {
            return;
        }
        let target = sh.head_target.load(Ordering::SeqCst);
        let due = last.is_none_or(|t| sh.d.clock.monotonic().saturating_sub(t) >= HEAD_MIN_GAP);
        if target > sent && due && sh.state_u8() == S_LIVE && sh.halted().is_none() {
            match sh.permit(Class::Aux) {
                Ok(permit) => {
                    last = Some(sh.d.clock.monotonic());
                    match sh.net.put_head(permit, CommitSeq(target - 1)) {
                        Ok(()) => {
                            sent = target;
                            sh.c.head_put.fetch_add(1, Ordering::SeqCst);
                            if point!(sh, "sync.head.after_put").is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            sh.c.head_failed.fetch_add(1, Ordering::SeqCst);
                            tracing::warn!(error = %e, "head was not updated (advisory)");
                        }
                    }
                }
                Err(Halt::Dead | Halt::Shutdown) => return,
                Err(_) => {}
            }
        }
        wait(&sh);
    }
}

/// P6: local `gc/<pass>` objects above `evidence_high`, verbatim, create-only,
/// at most [`EVIDENCE_PER_SEC`] per second. A 412 compares sizes: an equal
/// size is the same object; another size counts `evidence_collided` (a missing
/// G12 seed) and still advances.
pub(crate) fn evidence_loop(sh: Arc<Shared>) {
    let gap = Duration::from_secs(1) / EVIDENCE_PER_SEC;
    loop {
        if quit(&sh) {
            return;
        }
        if sh.state_u8() != S_LIVE || sh.halted().is_some() {
            wait(&sh);
            continue;
        }
        let high = sh.evidence_high.load(Ordering::SeqCst);
        let next = match sh.d.gc.evidence_passes() {
            Ok(p) => p.into_iter().find(|&p| p > high),
            Err(e) => {
                tracing::warn!(error = %e, "gc evidence could not be listed");
                None
            }
        };
        let Some(pass) = next else {
            wait(&sh);
            continue;
        };
        let obj = ObjRef::Evidence(pass);
        match sh.d.local.open(obj) {
            Ok(local) => {
                let permit = match sh.permit(Class::Aux) {
                    Ok(p) => p,
                    Err(Halt::Dead | Halt::Shutdown) => return,
                    Err(_) => {
                        wait(&sh);
                        continue;
                    }
                };
                let len = local.len();
                match sh.net.put_object(permit, obj, local) {
                    Ok(Created::Created) => {
                        sh.c.evidence_put.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(Created::Exists { size }) if size == len => {}
                    Ok(Created::Exists { size }) => {
                        sh.c.evidence_collided.fetch_add(1, Ordering::SeqCst);
                        tracing::warn!(pass, local = len, remote = size, "gc evidence collides with an object of the bucket: the pass floor was not seeded");
                    }
                    Err(e) => {
                        tracing::warn!(pass, error = %e, "gc evidence was not uploaded; retrying");
                        sh.backoff(0);
                        continue;
                    }
                }
                if point!(sh, "sync.evidence.after_put").is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Pruned locally beyond the bound: nothing to upload.
            }
            Err(e) => {
                tracing::warn!(pass, error = %e, "gc evidence could not be read; retrying");
                sh.backoff(0);
                continue;
            }
        }
        sh.evidence_high.fetch_max(pass, Ordering::SeqCst);
        sh.write_hint();
        sh.d.clock.sleep(gap);
    }
}
