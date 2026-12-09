//! The evict door (M12, B4b): the one way the cache drops a local sealed
//! segment while the bucket keeps it.
//!
//! The evictor (run C) decides **whether** a segment may go: the pins, the
//! HEAD, the lease. This file does the durable part, in the order the plan
//! fixes (design 5.2), and re-checks what could have changed meanwhile.
//!
//! # The order
//!
//! 0. [`evict_ticket`](TieredSegments::evict_ticket): take the reset
//!    generation and a segment token. The caller takes it **before** its
//!    pin checks and the HEAD, so a reset or a delete after them is seen.
//! 1. Read the local footer and the file size. No file: skip.
//! 2. Read the raw trailer and the footer envelope of the sealed file, and
//!    authenticate exactly those bytes as the segment's footer.
//! 3. `crashpoint!("evict.before_sidecar")`.
//! 4. Under the persist gate **held for reading**, after the token and the
//!    generation were checked: the footer sidecar, written with
//!    `put_forced`. A sidecar that already opens must hold the same bytes,
//!    else the segment stays (Fable S4).
//! 5. Under the same gate and the same checks: one `mark_evicted_many` for
//!    the whole batch. Every sidecar and record of the batch is durable
//!    before the first unlink. There is no undo: a check that fails stops the
//!    segment and writes nothing more.
//! 6. `crashpoint!("evict.before_unlink")`.
//! 7. Under the persist gate **held for writing**: the checks again, and the
//!    lease must be `Live` with the clock before `valid_until`. Then the
//!    unlink with its directory sync.
//! 8. `crashpoint!("evict.after_unlink")`.
//! 9. After the gate is dropped: the freed bytes go back to the space gate.
//!
//! A kill leaves a segment with its file and a record (undone by the
//! evictor's restart reconcile) or without its file and with a sidecar and a
//! record. No step reaches the bucket: the HEAD is the evictor's
//! ([`remote_has`](TieredSegments::remote_has)).
//!
//! The door never calls `TieredSegments::delete` or `reset` and never
//! reserves space.

use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;

use lunix_format::segment::{ContainerKind, Trailer, TRAILER_LEN};
use lunix_format::{Hint, SegId};
use lunix_iface::crashpoint;
use lunix_iface::space::SpaceKind;
use lunix_iface::store::SegmentStore;
use lunix_iface::{Error, Result};

use crate::inventory::sidecar::encode as encode_sidecar;
use crate::slab::entry::Kind;

use super::core::{read, write, Remote};
use super::flight::SegToken;
use super::footer::{open_footer, parse_trailer};
use super::stats::{add, bump};
use super::TieredSegments;

/// Why a segment was not evicted. None of them is an error: the file is
/// still local, and the caller decides what to count or retry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// The bucket is not trusted any more (past the fence grace).
    Untrusted,
    /// There is no local sealed file of the segment.
    NotLocal,
    /// The local footer or the raw tail could not be read, did not
    /// authenticate, or (for a store without `segment_tail`) the segment has no extent to find its file by.
    Footer,
    /// A sidecar that opens holds other bytes than the local footer.
    FooterMismatch,
    /// The segment was deleted since the ticket.
    Condemned,
    /// The tier was reset since the ticket.
    Reset,
    /// The lease is not `Live` or its clock is at or past `valid_until`.
    Lease,
}

/// What the door did with one segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvictOutcome {
    /// The file is unlinked; its sidecar and record are durable.
    Evicted {
        /// Bytes the unlink freed (what the local store reported).
        freed: u64,
        /// Bytes of the sidecar this eviction wrote (0 when an equal one was
        /// already there). They stay charged to `Cache`.
        sidecar: u64,
    },
    /// Nothing was unlinked.
    Skipped(Skip),
}

/// Step 0: what an eviction must still find true at its last step.
#[derive(Debug)]
#[must_use]
pub struct EvictTicket {
    seg: SegId,
    reset_gen: u64,
    token: SegToken,
}

impl EvictTicket {
    /// The segment.
    pub fn seg(&self) -> SegId {
        self.seg
    }
}

#[derive(Debug)]
struct Ready {
    ticket: EvictTicket,
    size: u64,
    sidecar: u64,
}

/// A batch whose sidecars and records are durable: [`TieredSegments::evict_commit`]
/// unlinks it.
#[derive(Debug)]
#[must_use]
pub struct PreparedBatch {
    ready: Vec<Ready>,
    skipped: Vec<(SegId, Skip)>,
}

impl PreparedBatch {
    /// The segments that are ready to be unlinked, in order.
    pub fn ready(&self) -> Vec<SegId> {
        self.ready.iter().map(|r| r.ticket.seg).collect()
    }

    /// The segments the preparation skipped, with the reason.
    pub fn skipped(&self) -> &[(SegId, Skip)] {
        &self.skipped
    }
}

/// The trailer and the raw envelope of a local sealed segment. The store's
/// own `segment_tail` is used first; a store without it (`Unsupported`) is
/// read through the fd of the segment's first extent, which a segment with no
/// extent cannot offer (`Ok(None)`: it stays).
fn read_tail(
    local: &dyn SegmentStore,
    seg: SegId,
    first: Option<Hint>,
    size: u64,
) -> Result<Option<(Trailer, Vec<u8>)>> {
    match local.segment_tail(seg) {
        Ok((raw, envelope)) => {
            let trailer =
                parse_trailer(&raw, Some(size), ContainerKind::Segment, seg).map_err(|_| {
                    Error::Corrupt {
                        what: "segment",
                        detail: "trailer does not fit the file",
                    }
                })?;
            return Ok(Some((trailer, envelope)));
        }
        Err(Error::Unsupported { .. }) => {}
        Err(e) => return Err(e),
    }
    let Some(hint) = first else {
        return Ok(None);
    };
    let loc = local.locate(&hint)?;
    let file = std::fs::File::from(loc.fd.try_clone()?);
    let tail_off = size.checked_sub(TRAILER_LEN as u64).ok_or(Error::Corrupt {
        what: "segment",
        detail: "shorter than a trailer",
    })?;
    let mut raw = [0u8; TRAILER_LEN];
    file.read_exact_at(&mut raw, tail_off)?;
    let trailer = parse_trailer(&raw, Some(size), ContainerKind::Segment, seg).map_err(|_| {
        Error::Corrupt {
            what: "segment",
            detail: "trailer does not fit the file",
        }
    })?;
    let mut envelope = vec![
        0u8;
        usize::try_from(trailer.footer_len).map_err(|_| Error::Corrupt {
            what: "segment",
            detail: "footer length",
        })?
    ];
    file.read_exact_at(&mut envelope, trailer.footer_off)?;
    Ok(Some((trailer, envelope)))
}

impl TieredSegments {
    /// True when `delete` was called on `seg` in this tier's life: the segment
    /// is condemned and is never evicted (carry 6).
    pub fn is_condemned(&self, seg: SegId) -> bool {
        self.shared.core.gens.is_deleted((Kind::Data, seg.raw()))
    }

    /// Whether the bucket holds `seg` with exactly `size` bytes: one HEAD
    /// (404 or another size is `Ok(false)`). Eviction's rule 2.
    ///
    /// # Errors
    /// `Refused` on a runtime thread or without a backend; the backend's
    /// error (no OS code) for anything but 200 and 404.
    pub fn remote_has(&self, seg: SegId, size: u64) -> Result<bool> {
        let Some(r) = &self.shared.core.remote else {
            return Err(Error::Refused {
                why: "no backend to ask",
            });
        };
        let key = r.fetch.key(ContainerKind::Segment, seg)?;
        match self.shared.block(r.fetch.head(&key))? {
            Ok(n) => Ok(n == size),
            Err(Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Step 0.
    ///
    /// # Errors
    /// `Refused` without a backend.
    pub fn evict_ticket(&self, seg: SegId) -> Result<EvictTicket> {
        let core = &self.shared.core;
        if core.remote.is_none() {
            return Err(Error::Refused {
                why: "eviction needs a backend",
            });
        }
        let reset_gen = core.reset_gen.load(Ordering::Acquire);
        let token = core.gens.token((Kind::Data, seg.raw()));
        Ok(EvictTicket {
            seg,
            reset_gen,
            token,
        })
    }

    fn stale(&self, t: &EvictTicket) -> Option<Skip> {
        let core = &self.shared.core;
        if core.reset_gen.load(Ordering::Acquire) != t.reset_gen {
            Some(Skip::Reset)
        } else if !t.token.is_current() {
            Some(Skip::Condemned)
        } else {
            None
        }
    }

    fn count_skip(&self, skip: Skip) {
        let c = &self.shared.core.counters;
        match skip {
            Skip::Untrusted => bump(&c.evict_skipped_untrusted),
            Skip::NotLocal => bump(&c.evict_skipped_not_local),
            Skip::Footer => bump(&c.evict_skipped_footer),
            Skip::FooterMismatch => bump(&c.evict_refused_footer_mismatch),
            Skip::Condemned => bump(&c.evict_skipped_condemned),
            Skip::Reset => bump(&c.evict_skipped_reset),
            Skip::Lease => bump(&c.evict_skipped_lease),
        }
    }

    /// Steps 1 to 5 for a batch: every segment's footer is read and
    /// authenticated and its sidecar written, then **one** inventory rewrite
    /// records all that are still current. Nothing is unlinked.
    ///
    /// # Errors
    /// The host error of a sidecar or inventory write (counted in
    /// `evict_write_failures`). Segments that were not skipped before it keep
    /// their file; sidecars already written stay (they are cache).
    pub fn evict_prepare(&self, tickets: Vec<EvictTicket>) -> Result<PreparedBatch> {
        let core = &self.shared.core;
        let Some(r) = &core.remote else {
            return Err(Error::Refused {
                why: "eviction needs a backend",
            });
        };
        let mut batch = PreparedBatch {
            ready: Vec::new(),
            skipped: Vec::new(),
        };
        if core.grace.past_grace() || !core.grace.remote_trusted() {
            for t in tickets {
                self.count_skip(Skip::Untrusted);
                batch.skipped.push((t.seg, Skip::Untrusted));
            }
            return Ok(batch);
        }
        for t in tickets {
            match self.prepare_one(r, t)? {
                Ok(ready) => batch.ready.push(ready),
                Err((seg, skip)) => {
                    self.count_skip(skip);
                    batch.skipped.push((seg, skip));
                }
            }
        }
        // Step 5, once for the batch.
        let _gate = read(&core.gate);
        let mut records: Vec<(SegId, u64)> = Vec::new();
        let mut current: Vec<Ready> = Vec::new();
        for ready in batch.ready.drain(..) {
            match self.stale(&ready.ticket) {
                None => {
                    records.push((ready.ticket.seg, ready.size));
                    current.push(ready);
                }
                Some(skip) => {
                    self.count_skip(skip);
                    batch.skipped.push((ready.ticket.seg, skip));
                }
            }
        }
        if let Err(e) = r.inventory.mark_evicted_many(&records) {
            bump(&core.counters.evict_write_failures);
            return Err(e);
        }
        batch.ready = current;
        Ok(batch)
    }

    /// Steps 1 to 4 for one segment. The outer `Result` is a host error.
    fn prepare_one(
        &self,
        r: &Remote,
        ticket: EvictTicket,
    ) -> Result<std::result::Result<Ready, (SegId, Skip)>> {
        let core = &self.shared.core;
        let seg = ticket.seg;
        let skip = |s: Skip| Ok(Err((seg, s)));
        let Some(size) = core.local.size(seg)? else {
            return skip(Skip::NotLocal);
        };
        let body = match core.local.footer(seg) {
            Ok(b) => b,
            Err(Error::NotFound { .. }) => return skip(Skip::NotLocal),
            Err(e) => {
                tracing::warn!(seg = seg.raw(), error = %e, "evict: the local footer cannot be read");
                return skip(Skip::Footer);
            }
        };
        let first = body.entries.first().map(|e| Hint {
            seg,
            off: e.off,
            clen: e.clen,
        });
        let (trailer, envelope) = match read_tail(&*core.local, seg, first, size) {
            Ok(Some(t)) => t,
            Ok(None) => return skip(Skip::Footer),
            Err(e) => {
                tracing::warn!(seg = seg.raw(), error = %e, "evict: the raw tail cannot be read");
                return skip(Skip::Footer);
            }
        };
        // The exact bytes that will be put must open as this segment's footer
        // and agree with what the local store itself opened.
        let opened = open_footer(
            &*core.meta,
            core.ovh,
            ContainerKind::Segment,
            seg,
            &trailer,
            &envelope,
        );
        match opened {
            Ok(f) if f.body == body => {}
            _ => return skip(Skip::Footer),
        }
        crashpoint!("evict.before_sidecar");
        // Step 4, under the gate held for reading.
        let _gate = read(&core.gate);
        if let Some(why) = self.stale(&ticket) {
            return skip(why);
        }
        let mut written = 0u64;
        if r.sidecars
            .open_footer(&*core.meta, core.ovh, ContainerKind::Segment, seg)
            .is_some()
        {
            if !r.sidecars.holds(seg, &trailer, &envelope)? {
                tracing::warn!(
                    seg = seg.raw(),
                    "evict: a sidecar holds other bytes than the local footer; the segment stays"
                );
                return skip(Skip::FooterMismatch);
            }
        } else {
            if let Err(e) = r.sidecars.put_forced(seg, &trailer, &envelope) {
                bump(&core.counters.evict_write_failures);
                return Err(e);
            }
            written = encode_sidecar(&trailer, &envelope)
                .map(|b| u64::try_from(b.len()).unwrap_or(u64::MAX))
                .unwrap_or(0);
        }
        Ok(Ok(Ready {
            ticket,
            size,
            sidecar: written,
        }))
    }

    /// Steps 6 to 9: unlinks what [`evict_prepare`](Self::evict_prepare)
    /// made durable, one segment at a time. One result per segment of the
    /// batch (the preparation's skips first).
    pub fn evict_commit(&self, batch: PreparedBatch) -> Vec<(SegId, Result<EvictOutcome>)> {
        let core = &self.shared.core;
        let mut out: Vec<(SegId, Result<EvictOutcome>)> = batch
            .skipped
            .iter()
            .map(|(seg, why)| (*seg, Ok(EvictOutcome::Skipped(*why))))
            .collect();
        for ready in batch.ready {
            let seg = ready.ticket.seg;
            crashpoint!("evict.before_unlink");
            let freed = {
                let gate = write(&core.gate);
                let stopped = self
                    .stale(&ready.ticket)
                    .or_else(|| (!core.grace.lease_live()).then_some(Skip::Lease));
                if let Some(why) = stopped {
                    drop(gate);
                    self.count_skip(why);
                    out.push((seg, Ok(EvictOutcome::Skipped(why))));
                    continue;
                }
                core.local.delete(seg)
            };
            crashpoint!("evict.after_unlink");
            match freed {
                Ok(freed) => {
                    if freed > 0 {
                        core.space.release(SpaceKind::Segments, freed);
                    }
                    bump(&core.counters.evicted_segments);
                    add(&core.counters.evicted_bytes, freed);
                    out.push((
                        seg,
                        Ok(EvictOutcome::Evicted {
                            freed,
                            sidecar: ready.sidecar,
                        }),
                    ));
                }
                Err(e) => out.push((seg, Err(e))),
            }
        }
        out
    }

    /// The whole of 5.2 for one segment: ticket, prepare, commit.
    ///
    /// # Errors
    /// As the three steps.
    pub fn evict_segment(&self, seg: SegId) -> Result<EvictOutcome> {
        let ticket = self.evict_ticket(seg)?;
        let batch = self.evict_prepare(vec![ticket])?;
        self.evict_commit(batch).into_iter().next().map_or_else(
            || {
                Err(Error::Invalid {
                    why: "eviction of one segment gave no result",
                })
            },
            |(_, r)| r,
        )
    }
}
