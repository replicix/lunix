//! Footers of containers the local disk does not hold (M10, C4).
//!
//! The order is fixed: the local file; then the sidecar, authenticated again
//! on every use; then the bucket (the size from the inventory, else one HEAD;
//! a ranged GET of the 64 trailer bytes; a ranged GET of the envelope), where
//! the footer is authenticated before anything is persisted as a sidecar.
//!
//! # What an error means
//!
//! GC reads `NotFound` from `footer()` as "this segment does not exist"
//! (`FooterCache::insert_read`), so `NotFound` is returned only for a segment
//! that is not local, not named by the inventory, and not in the bucket (a
//! HEAD or a GET says 404). A 404 on a segment the inventory names is
//! `Corrupt`, in every fence state: GC runs locally while fenced and must never
//! mistake an unreachable footer for an absent segment (S7). Every other
//! failure (`Io`, `Auth`, `Corrupt`) stops the mark.
//!
//! # Single flight
//!
//! GC prefetches footers with several threads: one fetch per container, the
//! others wait for its result. The leader runs on its own (blocking) thread,
//! so there is no task to own; a guard completes the slot if the leader's
//! thread unwinds. Its waits are the backend's own bounded calls.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use bytes::Bytes;
use lunix_format::segment::{ContainerKind, FooterBody, Trailer, TRAILER_LEN};
use lunix_format::ObjId;
use lunix_iface::{Error, ErrorKind, Result};
use lunix_s3::ReadClass;

use crate::slab::entry::Kind;

use super::core::{kind_of, lock, read, Core, Remote};
use super::flight::{FlightError, SegToken};
use super::footer::{open_footer, parse_trailer};
use super::stats::bump;

type Outcome = std::result::Result<FooterBody, FlightError>;

/// The result of one footer fetch, shared with whoever asked meanwhile.
#[derive(Debug, Default)]
pub(crate) struct FooterSlot {
    st: Mutex<Option<Outcome>>,
    cv: Condvar,
}

impl FooterSlot {
    fn complete(&self, r: Outcome) {
        let mut g = lock(&self.st);
        if g.is_none() {
            *g = Some(r);
        }
        self.cv.notify_all();
    }

    fn wait(&self) -> Outcome {
        let mut g = lock(&self.st);
        loop {
            if let Some(r) = g.as_ref() {
                return r.clone();
            }
            g = self.cv.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

pub(crate) type FooterFlights = Mutex<HashMap<(Kind, u64), Arc<FooterSlot>>>;

/// Completes the slot and frees the key whichever way the leader ends.
struct Lead<'a> {
    flights: &'a FooterFlights,
    key: (Kind, u64),
    slot: Arc<FooterSlot>,
}

impl Lead<'_> {
    fn finish(&self, r: Outcome) {
        // The key goes before the wake-up, as for extent flights (d181c55d):
        // a caller that wakes with an error and asks again at once must start
        // a new fetch, not join this finished slot. Only this leader's slot:
        // `finish` runs twice (explicitly and from `Drop`), and between the
        // two a newer leader of the key may have put its own slot there
        // (review 30 N3, R-N1).
        {
            let mut m = lock(self.flights);
            if m.get(&self.key).is_some_and(|s| Arc::ptr_eq(s, &self.slot)) {
                m.remove(&self.key);
            }
        }
        self.slot.complete(r);
    }
}

impl Drop for Lead<'_> {
    fn drop(&mut self) {
        self.finish(Err(FlightError::Aborted));
    }
}

fn what_of(ck: ContainerKind) -> &'static str {
    match ck {
        ContainerKind::Segment => "segment",
        ContainerKind::MapPack => "map pack",
    }
}

impl Core {
    /// The footer of container `id`, on the calling (blocking) thread.
    ///
    /// # Errors
    /// As the module documentation says.
    pub(crate) fn footer(
        self: &Arc<Self>,
        ck: ContainerKind,
        id: ObjId,
        class: ReadClass,
    ) -> Result<FooterBody> {
        let local = match ck {
            ContainerKind::Segment => self.local.footer(id),
            ContainerKind::MapPack => self.local_packs.pack_footer(id),
        };
        match local {
            Ok(b) => {
                bump(&self.counters.footer_local);
                return Ok(b);
            }
            Err(Error::NotFound { .. }) => {}
            Err(e) => return Err(e),
        }
        let Some(remote) = &self.remote else {
            return Err(Error::NotFound { what: what_of(ck) });
        };
        if let Some(f) = remote.sidecars.open_footer(&*self.meta, self.ovh, ck, id) {
            bump(&self.counters.footer_sidecar_hits);
            return Ok(f.body);
        }
        if self.flights.is_closed() {
            // A shut down tier asks the bucket for nothing (the doc of
            // `shutdown`; review 31 N7): what a sidecar or the local file
            // answered above still stands.
            return Err(Error::Closed);
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(Error::Refused {
                why: "blocking call on a runtime thread",
            });
        }
        let key = (kind_of(ck), id.raw());
        let (slot, leader) = {
            let mut m = lock(&self.footer_flights);
            match m.get(&key) {
                Some(s) => (Arc::clone(s), false),
                None => {
                    let s = Arc::new(FooterSlot::default());
                    m.insert(key, Arc::clone(&s));
                    (s, true)
                }
            }
        };
        if !leader {
            return slot.wait().map_err(Error::from);
        }
        let lead = Lead {
            flights: &self.footer_flights,
            key,
            slot,
        };
        let got = self.rt.block_on(self.fetch_footer(ck, id, class));
        lead.finish(match &got {
            Ok(b) => Ok(b.clone()),
            Err(e) => Err(FlightError::from(e)),
        });
        got
    }

    /// What a 404 means for a footer: never `NotFound` for a segment the
    /// inventory names, whatever the fence state.
    fn classify_footer(&self, e: Error, ck: ContainerKind, id: ObjId) -> Error {
        if !matches!(e, Error::NotFound { .. }) {
            return e;
        }
        if ck == ContainerKind::Segment && self.inventory_names(id.raw()) {
            tracing::warn!(
                seg = id.raw(),
                "tier: a segment the inventory names has no footer in the bucket"
            );
            bump(&self.counters.named_object_missing);
            return Error::Corrupt {
                what: "segment",
                detail: "named object missing from the bucket",
            };
        }
        Error::NotFound { what: what_of(ck) }
    }

    async fn fetch_footer(
        self: &Arc<Self>,
        ck: ContainerKind,
        id: ObjId,
        class: ReadClass,
    ) -> Result<FooterBody> {
        let Some(remote) = &self.remote else {
            return Err(Error::NotFound { what: what_of(ck) });
        };
        let token = Arc::new(self.gens.token((kind_of(ck), id.raw())));
        let reset_gen = self.reset_gen.load(std::sync::atomic::Ordering::Acquire);
        let key = remote.fetch.key(ck, id)?;
        let hinted = (ck == ContainerKind::Segment)
            .then(|| remote.inventory.size(id))
            .flatten();
        let mut size = match hinted {
            Some(s) => s,
            None => remote
                .fetch
                .head(&key)
                .await
                .map_err(|e| self.classify_footer(e, ck, id))?,
        };
        // A size from a HEAD is the bucket's own: no second opinion.
        let mut corrected = hinted.is_none();
        loop {
            match self.footer_attempt(remote, &key, ck, id, size, class).await {
                Ok((trailer, envelope, body)) => {
                    bump(&self.counters.footer_gets);
                    // The footer opened, so it is authentic: only now is it
                    // written down.
                    let t = Arc::clone(&token);
                    let put = self
                        .blocking(move |c| {
                            c.persist_sidecar(&t, reset_gen, id, &trailer, &envelope);
                        })
                        .await;
                    if let Err(e) = put {
                        tracing::warn!(error = %e, "tier: the sidecar step failed");
                    }
                    return Ok(body);
                }
                Err(e) if !corrected && !matches!(e, Error::NotFound { .. }) => {
                    corrected = true;
                    match remote.fetch.head(&key).await {
                        Ok(real) if real != size => {
                            size = real;
                            self.store_size(&token, reset_gen, id, real).await;
                        }
                        _ => return Err(self.finish_error(e, ck, id)),
                    }
                }
                Err(e) => return Err(self.finish_error(e, ck, id)),
            }
        }
    }

    fn finish_error(&self, e: Error, ck: ContainerKind, id: ObjId) -> Error {
        if matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt) {
            bump(&self.counters.remote_verify_failures);
        }
        self.classify_footer(e, ck, id)
    }

    /// The trailer, then the envelope, authenticated.
    async fn footer_attempt(
        &self,
        remote: &Remote,
        key: &lunix_s3::ObjectKey,
        ck: ContainerKind,
        id: ObjId,
        size: u64,
        class: ReadClass,
    ) -> Result<(Trailer, Bytes, FooterBody)> {
        let tail = u64::try_from(TRAILER_LEN).map_err(|_| Error::Invalid {
            why: "trailer length",
        })?;
        let start = size.checked_sub(tail).ok_or(Error::Corrupt {
            what: "footer",
            detail: "object is shorter than a trailer",
        })?;
        let tbytes = remote.fetch.range(key, start..size, class).await?;
        let trailer = parse_trailer(&tbytes, Some(size), ck, id).map_err(Error::from)?;
        let end = trailer
            .footer_off
            .checked_add(u64::from(trailer.footer_len))
            .ok_or(Error::Corrupt {
                what: "footer",
                detail: "footer range overflows",
            })?;
        let envelope = remote
            .fetch
            .range(key, trailer.footer_off..end, class)
            .await?;
        let footer =
            open_footer(&*self.meta, self.ovh, ck, id, &trailer, &envelope).map_err(Error::from)?;
        Ok((trailer, envelope, footer.body))
    }

    /// Writes the sidecar of an authenticated footer, unless the segment was
    /// deleted or the tier reset since the fetch started. A refusal of the
    /// space gate is counted by the sidecars and costs only a later fetch.
    pub(crate) fn persist_sidecar(
        &self,
        token: &SegToken,
        reset_gen: u64,
        id: ObjId,
        trailer: &Trailer,
        envelope: &[u8],
    ) {
        let Some(r) = &self.remote else {
            return;
        };
        let _gate = read(&self.gate);
        if !self.persist_current(reset_gen, token) {
            bump(&self.counters.inserts_skipped_stale);
            return;
        }
        match r.sidecars.put(id, trailer, envelope) {
            Ok(()) => {}
            // A full cache or a read-only volume: the footer is fetched again
            // next time, which costs nothing worth a warning per footer.
            Err(Error::NoSpace | Error::ReadOnly) => {}
            Err(e) => {
                tracing::warn!(error = %e, seg = id.raw(), "tier: cannot write a footer sidecar");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_leader_does_not_remove_a_newer_leaders_slot() {
        let flights: FooterFlights = Mutex::new(HashMap::new());
        let key = (Kind::Data, 7);
        let slot_of = |flights: &FooterFlights| {
            let s = Arc::new(FooterSlot::default());
            lock(flights).insert(key, Arc::clone(&s));
            s
        };
        let first = Lead {
            flights: &flights,
            key,
            slot: slot_of(&flights),
        };
        first.finish(Err(FlightError::Aborted));
        assert!(
            lock(&flights).is_empty(),
            "the finished leader left its slot"
        );
        // A newer leader of the same key, then the first one's drop.
        let newer = slot_of(&flights);
        drop(first);
        let held = lock(&flights).get(&key).cloned();
        assert!(
            held.is_some_and(|s| Arc::ptr_eq(&s, &newer)),
            "the first leader's drop removed the newer leader's slot"
        );
    }
}
