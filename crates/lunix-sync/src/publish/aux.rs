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
        // `evidence_high` came from a hint that may outlive the local `gc/`
        // (a wiped directory, an import): a value above everything the local
        // store and the seeded floor can hold is not ours.
        let bound =
            sh.d.gc
                .next_pass()
                .map_or(u64::MAX, |n| n.saturating_sub(1));
        if sh.evidence_high.load(Ordering::SeqCst) > bound {
            tracing::warn!(bound, "evidence_high is above the local passes: dropped");
            sh.evidence_high.store(0, Ordering::SeqCst);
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
                let stop = || sh.denied(Class::Aux).is_some();
                match sh.net.put_object(permit, obj, local, &stop) {
                    Ok(Created::Created) => {
                        sh.c.evidence_put.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(Created::Exists { size }) if size == len => {}
                    Ok(Created::Exists { size }) => {
                        sh.c.evidence_collided.fetch_add(1, Ordering::SeqCst);
                        tracing::warn!(pass, local = len, remote = size, "gc evidence collides with an object of the bucket: the pass floor was not seeded");
                    }
                    // Stopped by the gate: the next permit says what now.
                    Err(e) if lunix_s3::is_stopped(&e) => continue,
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
                tracing::warn!(pass, "gc evidence is gone locally: skipped");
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

/// The highest `gc/<pass>` object the bucket holds (0 for none): one LIST of
/// `gc/` at attach. The attach hands it to
/// [`GcStateStore::seed_pass_floor`](lunix_iface::store::GcStateStore::seed_pass_floor)
/// so the local collector never numbers a pass the bucket already holds
/// (G12, FZ5); without it every upload collides with the earlier owner's
/// objects and `evidence_collided` counts it.
///
/// # Errors
/// The client's error for any page.
pub fn bucket_gc_high(backend: &lunix_s3::Backend) -> lunix_iface::Result<u64> {
    let page_max = backend.asynch().config().list_max;
    let mut high = 0u64;
    let mut cursor: Option<String> = None;
    loop {
        let page = backend.list("gc/", cursor.as_deref(), page_max)?;
        for e in &page.entries {
            let Some(hex) = e.key.strip_prefix("gc/") else {
                continue;
            };
            if hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                if let Ok(p) = u64::from_str_radix(hex, 16) {
                    high = high.max(p);
                }
            }
        }
        match page.next {
            Some(n) if cursor.as_deref().is_none_or(|c| n.as_str() > c) => cursor = Some(n),
            Some(_) => {
                return Err(lunix_iface::Error::Refused {
                    why: "the LIST cursor did not advance",
                })
            }
            None => return Ok(high),
        }
    }
}
