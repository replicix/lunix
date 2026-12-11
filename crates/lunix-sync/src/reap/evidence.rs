//! The bucket's `gc/` evidence is bounded (design 6, rule 6, B7 of review 41).
//!
//! The newest [`KEEP`] objects stay; the oldest beyond that are deleted, at
//! most [`PER_PASS`] per call. The delete does not pass the collector's
//! eligibility rule (an evidence object is not a root of anything), but it
//! passes **every check of the reaper**: the fence, `Live`, the epoch and the
//! time are applied per key by [`RemoteDeleter::delete_batch`] (B7). The
//! numbers are the ones the pass floor needs: the newest object always stays,
//! so [`bucket_gc_high`](crate::publish::bucket_gc_high) never goes down.

use lunix_iface::gc::{DeleteFence, RemoteDeleter, RemoteKey};
use lunix_iface::Result;

/// Evidence objects the bucket keeps.
pub const KEEP: usize = 1_024;

/// Evidence objects one call deletes at most.
pub const PER_PASS: usize = 16;

/// What one prune did, by pass number.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Pruned {
    /// Confirmed deleted (or already gone).
    pub deleted: Vec<u64>,
    /// Not sent (fence, lease, prep) or ambiguous: left for a later pass.
    pub kept: Vec<u64>,
    /// Objects still above [`KEEP`] after this call.
    pub over: usize,
}

/// Deletes the oldest evidence beyond [`KEEP`], at most [`PER_PASS`].
/// `passes` is the bucket's `gc/` listing (any order, duplicates ignored).
///
/// # Errors
/// The deleter's error (`Closed`); a failure of one key is in [`Pruned`].
pub fn prune(passes: &[u64], deleter: &dyn RemoteDeleter, fence: &DeleteFence) -> Result<Pruned> {
    let mut sorted = passes.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let excess = sorted.len().saturating_sub(KEEP);
    let take = excess.min(PER_PASS);
    let victims: Vec<u64> = sorted.iter().copied().take(take).collect();
    let mut keys = Vec::with_capacity(victims.len());
    for &pass in &victims {
        keys.push(RemoteKey::new(lunix_format::paths::gc_pass(pass)?)?);
    }
    let mut out = Pruned::default();
    if !keys.is_empty() {
        let report = deleter.delete_batch(fence, &keys)?;
        let pass_of = |k: &RemoteKey| {
            victims
                .iter()
                .copied()
                .zip(&keys)
                .find(|(_, key)| *key == k)
                .map(|(p, _)| p)
        };
        for k in report.deleted.iter().chain(&report.already_gone) {
            out.deleted.extend(pass_of(k));
        }
        for k in report.unsent.iter().chain(&report.ambiguous) {
            out.kept.extend(pass_of(k));
        }
    }
    out.over = excess.saturating_sub(out.deleted.len());
    Ok(out)
}
