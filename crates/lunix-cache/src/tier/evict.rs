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
//!    [`prove`](TieredSegments::prove) makes the HEAD with that ticket and
//!    records the size it proved in it. A ticket with no proof, or a local
//!    file of another size than the proof, is not evicted: no path unlinks
//!    without evidence (Fable S5).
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
//! 7. Under the persist gate **held for reading** (it already excludes the
//!    bump of `delete` and the whole of `reset`, and does not stall the
//!    persist steps of readers across the unlink, Fable S1): the checks
//!    again, the `Evicted` record must still exist (a rebuild may have
//!    dropped it, S6), and the lease must be `Live` with the clock before
//!    `valid_until`. Then the unlink with its directory sync.
//! 8. `crashpoint!("evict.after_unlink")`.
//! 9. After the gate is dropped: the freed bytes go back to the space gate.
//!
//! A kill leaves a segment with its file and a record (undone by the
//! evictor's restart reconcile) or without its file and with a sidecar and a
//! record. No step reaches the bucket: the HEAD is the evictor's
//! ([`remote_has`](TieredSegments::remote_has)).
//!
//! A host error of one segment is that segment's skip, never the batch's; only
//! the inventory rewrite fails a batch. The door never calls
//! `TieredSegments::delete` or `reset` and never reserves space.

use std::collections::BTreeSet;
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::sync::RwLockReadGuard;
use std::time::Instant;

use lunix_format::segment::{ContainerKind, Trailer, TRAILER_LEN};
use lunix_format::{Hint, SegId};
use lunix_iface::crashpoint;
use lunix_iface::space::SpaceKind;
use lunix_iface::store::SegmentStore;
use lunix_iface::{Error, Result};

use crate::inventory::State;
use crate::slab::entry::Kind;

use super::core::{read, Remote};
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
    /// authenticate, or (for a store without `segment_tail`) the segment has
    /// no extent to find its file by.
    Footer,
    /// A sidecar that opens holds other bytes than the local footer.
    FooterMismatch,
    /// The segment was deleted since the ticket.
    Condemned,
    /// The tier was reset since the ticket.
    Reset,
    /// The lease is not `Live` or its clock is at or past `valid_until`.
    Lease,
    /// The caller's permit (the evictor's guard) refused just before the
    /// unlink: this segment and the rest of the batch keep their files.
    Guard,
    /// A host error on this segment alone (its size, its sidecar). The rest
    /// of the batch went on.
    Io,
    /// The ticket holds no proof ([`TieredSegments::prove`]) of the size the
    /// local file has now.
    Unproven,
    /// The segment's `Evicted` record was gone at the unlink (a rebuild or a
    /// forget dropped it): the invariant would not hold.
    NoRecord,
}

/// What the door did with one segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvictOutcome {
    /// The file is unlinked; its sidecar and record are durable.
    Evicted {
        /// Bytes the unlink freed (what the local store reported; the
        /// segment's size when the unlink's directory sync failed after the
        /// file was gone).
        freed: u64,
        /// Bytes of the sidecar this eviction wrote (0 when an equal one was
        /// already there). They stay charged to `Cache`.
        sidecar: u64,
    },
    /// Nothing was unlinked.
    Skipped(Skip),
}

/// Step 0: what an eviction must still find true at its last step, and the
/// size the bucket was proven to hold.
#[derive(Debug)]
#[must_use]
pub struct EvictTicket {
    seg: SegId,
    reset_gen: u64,
    token: SegToken,
    proven: Option<u64>,
}

impl EvictTicket {
    /// The segment.
    pub fn seg(&self) -> SegId {
        self.seg
    }

    /// Gives the proof up (the pins found the segment after the HEAD).
    pub(crate) fn forget_proof(&mut self) {
        self.proven = None;
    }

    /// The size a HEAD proved the bucket holds, set by
    /// [`TieredSegments::prove`]; `None` before it.
    pub fn proven(&self) -> Option<u64> {
        self.proven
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
    /// (404 or another size is `Ok(false)`). Eviction's rule 2. Use
    /// [`prove`](Self::prove) to keep the answer in a ticket.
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

    /// [`remote_has`](Self::remote_has) for a ticket: on a 200 with `size`
    /// the ticket keeps that size as its proof, else it keeps none. Only a
    /// proven ticket is evicted, and only while the local file has the
    /// proven size.
    ///
    /// # Errors
    /// As `remote_has`; the ticket then has no proof.
    pub fn prove(&self, ticket: &mut EvictTicket, size: u64) -> Result<bool> {
        ticket.proven = None;
        let held = self.remote_has(ticket.seg, size)?;
        ticket.proven = held.then_some(size);
        Ok(held)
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
            proven: None,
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

    /// The persist gate for reading, with the time spent waiting for it
    /// counted (`evict_waited_ms`).
    fn gate_read(&self) -> RwLockReadGuard<'_, ()> {
        let core = &self.shared.core;
        let t0 = Instant::now();
        let guard = read(&core.gate);
        let ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        if ms > 0 {
            add(&core.counters.evict_waited_ms, ms);
        }
        guard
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
            Skip::Guard => bump(&c.evict_skipped_guard),
            Skip::Io => bump(&c.evict_skipped_io),
            Skip::Unproven => bump(&c.evict_skipped_unproven),
            Skip::NoRecord => bump(&c.evict_skipped_no_record),
        }
    }

    /// Steps 1 to 5 for a batch: every segment's footer is read and
    /// authenticated and its sidecar written, then **one** inventory rewrite
    /// records all that are still current. Nothing is unlinked. A segment
    /// named twice is prepared once. A ticket with no proof for the local
    /// size is skipped.
    ///
    /// # Errors
    /// The host error of the inventory rewrite (counted in
    /// `evict_write_failures`): the whole batch keeps its files; sidecars
    /// already written stay (they are cache). A host error of one segment is
    /// that segment's [`Skip::Io`].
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
        let mut seen = BTreeSet::new();
        let tickets: Vec<EvictTicket> =
            tickets.into_iter().filter(|t| seen.insert(t.seg)).collect();
        // Before any write: a lease the commit would refuse must not leave
        // forced sidecars and records behind (Fable N4).
        let refusal = if core.grace.past_grace() || !core.grace.remote_trusted() {
            Some(Skip::Untrusted)
        } else if !core.grace.lease_live() {
            Some(Skip::Lease)
        } else {
            None
        };
        if let Some(why) = refusal {
            for t in tickets {
                self.count_skip(why);
                batch.skipped.push((t.seg, why));
            }
            return Ok(batch);
        }
        for t in tickets {
            match self.prepare_one(r, t) {
                Ok(ready) => batch.ready.push(ready),
                Err((seg, skip)) => {
                    self.count_skip(skip);
                    batch.skipped.push((seg, skip));
                }
            }
        }
        // Step 5, once for the batch.
        let _gate = self.gate_read();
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

    /// Steps 1 to 4 for one segment.
    fn prepare_one(
        &self,
        r: &Remote,
        ticket: EvictTicket,
    ) -> std::result::Result<Ready, (SegId, Skip)> {
        let core = &self.shared.core;
        let seg = ticket.seg;
        let skip = |s: Skip| -> std::result::Result<Ready, (SegId, Skip)> { Err((seg, s)) };
        let io = |what: &'static str, e: &Error| -> std::result::Result<Ready, (SegId, Skip)> {
            tracing::warn!(seg = seg.raw(), what, error = %e, "evict: host error on one segment; it stays");
            Err((seg, Skip::Io))
        };
        let size = match core.local.size(seg) {
            Ok(Some(n)) => n,
            Ok(None) => return skip(Skip::NotLocal),
            Err(e) => return io("size", &e),
        };
        if ticket.proven != Some(size) {
            return skip(Skip::Unproven);
        }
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
        let _gate = self.gate_read();
        if let Some(why) = self.stale(&ticket) {
            return skip(why);
        }
        let opens = r
            .sidecars
            .open_footer(&*core.meta, core.ovh, ContainerKind::Segment, seg)
            .is_some();
        let equal = if opens {
            match r.sidecars.holds(seg, &trailer, &envelope) {
                Ok(true) => true,
                // Gone between the two reads: put it (N5). Else other bytes.
                Ok(false)
                    if r.sidecars
                        .open_footer(&*core.meta, core.ovh, ContainerKind::Segment, seg)
                        .is_none() =>
                {
                    false
                }
                Ok(false) => {
                    tracing::warn!(
                        seg = seg.raw(),
                        "evict: a sidecar holds other bytes than the local footer; the segment stays"
                    );
                    return skip(Skip::FooterMismatch);
                }
                Err(e) => return io("sidecar read", &e),
            }
        } else {
            false
        };
        let written = if equal {
            // The file is equal, but a put that failed at its directory sync
            // may have left it unsynced: make it durable before the unlink
            // (Fable S3).
            if let Err(e) = r.sidecars.sync_dir() {
                bump(&core.counters.evict_write_failures);
                return io("sidecar directory sync", &e);
            }
            0
        } else {
            match r.sidecars.put_forced(seg, &trailer, &envelope) {
                Ok(n) => n,
                Err(e) => {
                    bump(&core.counters.evict_write_failures);
                    return io("sidecar put", &e);
                }
            }
        };
        Ok(Ready {
            ticket,
            size,
            sidecar: written,
        })
    }

    /// [`evict_commit_permitted`](Self::evict_commit_permitted) with a permit
    /// that always says yes: the door's own seam, for callers that have no
    /// guard. The evictor never uses it.
    pub fn evict_commit(&self, batch: PreparedBatch) -> Vec<(SegId, Result<EvictOutcome>)> {
        self.evict_commit_permitted(batch, &|| true)
    }

    /// Steps 6 to 9: unlinks what [`evict_prepare`](Self::evict_prepare)
    /// made durable, one segment at a time. One result per segment of the
    /// batch (the preparation's skips first).
    ///
    /// `permit` is asked immediately before each unlink (the proof and the
    /// HEADs lie some time behind). Once it says no, nothing more is unlinked
    /// and the rest of the batch is `Skipped(Guard)`. It runs outside the
    /// persist gate, so it takes no lock the tier holds (the read guard can
    /// wait out the whole of `reset`, so the answer may be old when the guard
    /// is taken); the lease and reset checks that decide the unlink are made
    /// again under the read guard, after the permit.
    pub fn evict_commit_permitted(
        &self,
        batch: PreparedBatch,
        permit: &dyn Fn() -> bool,
    ) -> Vec<(SegId, Result<EvictOutcome>)> {
        let core = &self.shared.core;
        let mut out: Vec<(SegId, Result<EvictOutcome>)> = batch
            .skipped
            .iter()
            .map(|(seg, why)| (*seg, Ok(EvictOutcome::Skipped(*why))))
            .collect();
        let mut refused = false;
        for ready in batch.ready {
            let seg = ready.ticket.seg;
            crashpoint!("evict.before_unlink");
            // The last look before the unlink; a refusal ends the batch.
            refused = refused || !permit();
            if refused {
                self.count_skip(Skip::Guard);
                out.push((seg, Ok(EvictOutcome::Skipped(Skip::Guard))));
                continue;
            }
            // A read guard across the checks and the unlink: it excludes the
            // bump of `delete` and the whole of `reset`, and does not stall
            // the persist steps of readers for the length of an unlink.
            let freed = {
                let gate = self.gate_read();
                let recorded = core.remote.as_ref().is_some_and(|r| {
                    r.inventory
                        .get(seg)
                        .is_some_and(|e| e.state == State::Evicted && e.size == ready.size)
                });
                let stopped = self
                    .stale(&ready.ticket)
                    .or_else(|| (!core.grace.lease_live()).then_some(Skip::Lease))
                    .or_else(|| (!recorded).then_some(Skip::NoRecord));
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
                Err(e) => match core.local.size(seg) {
                    // The unlink happened and its directory sync failed: the
                    // file is gone, so a retry is `NotLocal` and GC frees 0.
                    // Release here or the ledger keeps the segment for ever
                    // (Fable S4).
                    Ok(None) => {
                        tracing::warn!(seg = seg.raw(), error = %e, "evict: the unlink's directory sync failed after the file was gone");
                        core.space.release(SpaceKind::Segments, ready.size);
                        bump(&core.counters.evict_unlink_unsynced);
                        bump(&core.counters.evicted_segments);
                        add(&core.counters.evicted_bytes, ready.size);
                        out.push((
                            seg,
                            Ok(EvictOutcome::Evicted {
                                freed: ready.size,
                                sidecar: ready.sidecar,
                            }),
                        ));
                    }
                    Ok(Some(_)) | Err(_) => {
                        bump(&core.counters.evict_unlink_failures);
                        out.push((seg, Err(e)));
                    }
                },
            }
        }
        out
    }
}
