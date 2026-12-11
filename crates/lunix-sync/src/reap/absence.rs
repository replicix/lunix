//! Absence confirmation (design 6, B5 of review 41, S8 of review 40).
//!
//! A segment that is dead, unnamed by any retained, pinned or window FULL and
//! of an earlier epoch may still have index entries (a lazy import's, or a
//! predecessor's). They are retired only on proof that the object is gone:
//! one HEAD of `segments/<id>` answering an **authenticated 404**. A listing
//! never retires anything (R11, import requirement 2), and a HEAD that fails
//! for any other reason makes no call to the rule at all.
//!
//! The rule itself is `lunix_gc::remote::epoch::absence`. This module adds the
//! I/O around it and keeps the order: judge without a request first (an id the
//! mark did not list, or a protected one, costs no HEAD), then HEAD, then
//! retire the confirmed ones in **one** index call. A live or named segment is
//! still HEADed: the 404 is what finds the integrity event below.
//!
//! Every 404 is believed, a missing bucket included (the client maps both to
//! "not found"). That is safe because only the rule's own guard lets a retire
//! through, and an integrity event retires nothing (review 45 N6).
//!
//! A 404 for a segment something still needs is an integrity event: `error!`
//! and a counter, nothing retired (`absent_but_named_segment_is_an_error_not_a_retire`).

use lunix_format::{Epoch, SegId};
use lunix_gc::remote::epoch::{absence, AboveMark, Absence, AbsenceFault, Head, LiveCopy, Named};
use lunix_iface::gc::{RemoteKey, RemoteObjects};
use lunix_iface::index::ChunkIndex;
use lunix_iface::Result;

/// Where confirmed-absent segments are retired (the chunk index).
pub trait Retire {
    /// Drops the entries of `segs` and clears their condemned flags, as one
    /// durable update.
    ///
    /// # Errors
    /// The index's error; nothing is assumed retired.
    fn retire(&self, segs: &[SegId]) -> Result<()>;
}

/// [`ChunkIndex::retire_segments`] as a [`Retire`].
#[derive(Clone, Copy)]
pub struct IndexRetire<'a>(pub &'a dyn ChunkIndex);

impl Retire for IndexRetire<'_> {
    fn retire(&self, segs: &[SegId]) -> Result<()> {
        self.0.retire_segments(segs)
    }
}

/// One segment the last complete mark of this tenure judged, with the facts
/// the rule needs. Built from the mark only; a segment the mark did not list
/// is [`LiveCopy::NotJudged`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Candidate {
    /// The segment.
    pub seg: SegId,
    /// The class of its id under the orphan rule (`AboveMark::without_token`
    /// when there is no rule): a protected id is never judged.
    pub above: AboveMark,
    /// What the mark found of its liveness.
    pub live: LiveCopy,
    /// Whether a retained, pinned or window FULL names it.
    pub named: Named,
}

/// What [`confirm`] did.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct AbsenceReport {
    /// Retired: authenticated absent, dead, unnamed, earlier epoch.
    pub retired: Vec<SegId>,
    /// The HEAD found the object: nothing changes.
    pub present: Vec<SegId>,
    /// Not judged (not listed by the mark, or a protected id): no HEAD.
    pub not_judged: Vec<SegId>,
    /// Absent although something needs it: nothing retired.
    pub integrity: Vec<(SegId, AbsenceFault)>,
    /// The HEAD failed (not a 404): no call to the rule, nothing changes.
    pub head_failed: Vec<SegId>,
}

fn key_of(seg: SegId) -> Result<RemoteKey> {
    RemoteKey::new(lunix_format::paths::segment(seg))
}

/// Confirms the absence of `candidates` and retires the ones the rule
/// allows, in one `retire` call. `current` is the token's epoch.
///
/// # Errors
/// The retire call's error. A HEAD error is not an error of the call: it is
/// in [`AbsenceReport::head_failed`] and that segment is left alone.
pub fn confirm(
    current: Epoch,
    candidates: &[Candidate],
    objs: &dyn RemoteObjects,
    retire: &dyn Retire,
) -> Result<AbsenceReport> {
    let mut report = AbsenceReport::default();
    for c in candidates {
        // Judge without a request first: the rule answers `NotJudged` before it
        // looks at the HEAD, so this is the rule's own refusal, not a copy.
        if absence(current, c.seg, c.above, c.live, c.named, Head::Absent) == Absence::NotJudged {
            report.not_judged.push(c.seg);
            continue;
        }
        let head = match key_of(c.seg).and_then(|key| objs.head(&key)) {
            Ok(Some(_)) => Head::Present,
            // The authenticated 404, the only proof.
            Ok(None) => Head::Absent,
            Err(error) => {
                tracing::warn!(seg = c.seg.raw(), %error, "absence HEAD failed: nothing is retired");
                report.head_failed.push(c.seg);
                continue;
            }
        };
        match absence(current, c.seg, c.above, c.live, c.named, head) {
            Absence::Present => report.present.push(c.seg),
            Absence::Retire => report.retired.push(c.seg),
            Absence::NotJudged => report.not_judged.push(c.seg),
            Absence::Integrity(fault) => {
                tracing::error!(
                    seg = c.seg.raw(),
                    ?fault,
                    "a segment that is still needed is absent from the bucket: nothing retired"
                );
                report.integrity.push((c.seg, fault));
            }
        }
    }
    if !report.retired.is_empty() {
        retire.retire(&report.retired)?;
    }
    Ok(report)
}
