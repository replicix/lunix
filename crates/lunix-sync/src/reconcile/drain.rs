//! The sliced publish drain: one implementation for the attach backlog and the
//! detach drain.
//!
//! [`Publisher::drain`] loops to its bound and has no cancel hook, so a caller
//! that must stop at a request (a shutdown, an operator cancel) cuts the bound
//! into slices and checks its flag between them. A slice never changes what
//! the drain proves: `Done` is the same fact at any slice size.

use std::time::Duration;

use lunix_format::CommitSeq;

use crate::publish::{Drained, PublishError, Publisher};

/// How a sliced drain ended (errors are [`PublishError`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlicedDrain {
    /// The authority tip reached the target.
    Done,
    /// The bound ran out; `tip` is where publication stood.
    TimedOut {
        /// The authority tip at the last slice.
        tip: CommitSeq,
    },
    /// The cancel check answered `true` between two slices.
    Cancelled,
}

/// Cancel and slice size for a drain. `slice: None` is one slice of the whole
/// bound, the behaviour of a plain [`Publisher::drain`].
#[derive(Clone, Copy)]
pub struct DrainCtl<'a> {
    /// The slice size.
    pub slice: Option<Duration>,
    /// Asked before every slice; `true` ends the drain.
    pub cancel: &'a dyn Fn() -> bool,
}

impl DrainCtl<'_> {
    /// No slicing, never cancelled.
    #[must_use]
    pub fn none() -> DrainCtl<'static> {
        DrainCtl {
            slice: None,
            cancel: &|| false,
        }
    }
}

impl std::fmt::Debug for DrainCtl<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrainCtl")
            .field("slice", &self.slice)
            .finish_non_exhaustive()
    }
}

/// Waits until the authority tip reaches `target`, in slices of `ctl.slice`,
/// for at most `bound` in all (counted per slice on the publisher's own clock,
/// so a test clock stays deterministic).
///
/// # Errors
/// What [`Publisher::drain`] answers.
pub fn drain_sliced(
    publisher: &Publisher,
    target: CommitSeq,
    bound: Duration,
    ctl: &DrainCtl<'_>,
) -> Result<SlicedDrain, PublishError> {
    // A zero slice would never use up the bound: treat it as no slicing.
    let slice = ctl.slice.filter(|s| !s.is_zero()).unwrap_or(bound);
    let mut left = bound;
    loop {
        if (ctl.cancel)() {
            return Ok(SlicedDrain::Cancelled);
        }
        let this = left.min(slice);
        match publisher.drain(target, this)? {
            Drained::Done => return Ok(SlicedDrain::Done),
            Drained::TimedOut { tip } => {
                left = left.saturating_sub(this);
                if left.is_zero() {
                    return Ok(SlicedDrain::TimedOut { tip });
                }
            }
        }
    }
}
