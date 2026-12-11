//! `ConfirmGone` (K5, D10): what the collector does with an unlisted
//! condemned segment of a volume with a remote tier.
//!
//! The unlisted segment is in no listing and its DELETE may not have landed
//! (an evicted segment whose record `retire_cache` forgot, a send that never
//! happened). The HEAD answers "is it gone", never "is it safe to delete", and
//! it comes at a later pass, not after a DELETE (R14). The request and the
//! tier calls it needs (`retire_cache` on a 404, `mark_remote` on a 200) are
//! made by [`Heads`](super::ports::Heads) on its own thread; this function
//! only asks and takes the answer, so nothing waits and no inventory lock is
//! taken under the coordinator mutex (R2, RC10, review 47 S3).

use lunix_format::SegId;

use super::ports::{Asked, Gone, HeadAnswer, Heads};

/// One step of the confirmation of `seg`.
///
/// * No answer yet: a HEAD is requested (idempotent) and the answer is
///   [`Gone::Pending`].
/// * `Absent` (an authenticated 404, the cache retired): [`Gone::Absent`].
/// * `Present` (a 200, the segment re-recorded as remote): [`Gone::Present`].
/// * `Failed`, or a HEAD thread that is gone: [`Gone::Failed`]; nothing
///   changes.
pub fn step(heads: &dyn Heads, seg: SegId) -> (Gone, Evidence) {
    match heads.take(seg) {
        None => match heads.request(seg) {
            Asked::Taken | Asked::Full => (Gone::Pending, Evidence::None),
            // The thread is gone: no answer will come (S14).
            Asked::Closed => (Gone::Failed, Evidence::Closed),
        },
        Some(HeadAnswer::Absent) => (Gone::Absent, Evidence::Absent),
        Some(HeadAnswer::Present) => (Gone::Present, Evidence::Rerecorded),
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
    /// The HEAD thread is gone (`heads_closed`).
    Closed,
}
