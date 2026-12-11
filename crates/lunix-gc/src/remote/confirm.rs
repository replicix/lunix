//! `ConfirmGone` (K5, D10): what the collector does with an unlisted
//! condemned segment of a volume with a remote tier.
//!
//! The unlisted segment is in no listing and its DELETE may not have landed
//! (an evicted segment whose record `retire_cache` forgot, a send that never
//! happened). The HEAD answers "is it gone", never "is it safe to delete", and
//! it comes at a later pass, not after a DELETE (R14). The request itself is
//! made by [`Heads`](super::ports::Heads) on its own thread; this function
//! only asks and takes the answer, so nothing waits under the coordinator
//! mutex.

use lunix_format::SegId;

use super::ports::{Gone, HeadAnswer, Heads, LocalSide};

/// One step of the confirmation of `seg`.
///
/// * No answer yet: a HEAD is requested (idempotent) and the answer is
///   [`Gone::Pending`].
/// * `Absent` (an authenticated 404): [`Gone::Absent`].
/// * `Present` (a 200): the segment is re-recorded as remote through the
///   tier ([`Gone::Present`]); a failed re-record is [`Gone::Failed`], so the
///   entry stays and the next pass asks again.
/// * `Failed`: [`Gone::Failed`]; nothing changes.
pub fn step(heads: &dyn Heads, local: &dyn LocalSide, seg: SegId) -> (Gone, Evidence) {
    match heads.take(seg) {
        None => {
            heads.request(seg);
            (Gone::Pending, Evidence::None)
        }
        Some(HeadAnswer::Absent) => (Gone::Absent, Evidence::Absent),
        Some(HeadAnswer::Present(size)) => match local.mark_remote(seg, size) {
            Ok(()) => (Gone::Present, Evidence::Rerecorded),
            Err(e) => {
                tracing::warn!(seg = seg.raw(), error = %e, "gc: a segment still in the bucket could not be re-recorded");
                (Gone::Failed, Evidence::Failed)
            }
        },
        Some(HeadAnswer::Failed) => (Gone::Failed, Evidence::Failed),
    }
}

/// Which counter the answer moves.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Evidence {
    /// No answer yet.
    None,
    /// `remote_gone_confirmed`.
    Absent,
    /// `remote_gone_rerecorded`.
    Rerecorded,
    /// The HEAD or the re-record failed.
    Failed,
}
