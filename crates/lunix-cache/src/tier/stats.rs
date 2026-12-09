//! The tier's counters: one per distinct cause, each incremented after the
//! effect it names happened.

use std::sync::atomic::{AtomicU64, Ordering};

macro_rules! counters {
    ($($(#[$m:meta])* $name:ident),* $(,)?) => {
        /// The live counters; shared by the fetcher, the flights and the read
        /// paths.
        #[derive(Debug, Default)]
        pub(crate) struct Counters { $(pub(crate) $name: AtomicU64),* }

        /// The tier's figures at one moment.
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct MissStats {
            $($(#[$m])* pub $name: u64),*
        }

        impl Counters {
            pub(crate) fn snapshot(&self) -> MissStats {
                MissStats { $($name: self.$name.load(Ordering::Relaxed)),* }
            }
        }
    };
}

counters! {
    /// Extents served from the local store.
    local_hits,
    /// Extents and nodes served from the slab.
    slab_hits,
    /// Extents and nodes served from a remote fetch.
    remote_reads,
    /// Ranged GETs that returned.
    remote_gets,
    /// Whole-object GETs that returned.
    remote_whole_gets,
    /// HEADs that returned.
    remote_heads,
    /// Bytes the GETs returned.
    remote_bytes,
    /// Requests the backend failed (any class of error).
    remote_errors,
    /// Waits that gave up at `read_timeout`; the flight went on.
    remote_read_timeouts,
    /// Extents, nodes or footers fetched from the bucket that failed their
    /// checks (after the one refetch).
    remote_verify_failures,
    /// Refetches of bytes that failed the pre-insert check (S12).
    remote_verify_refetch,
    /// Whole regions whose hash differed from the footer's (S13).
    seg_hash_failures,
    /// A 404 on an object the inventory names.
    named_object_missing,
    /// A 404 on an extent or node read after the fence grace (S7).
    remote_gone_after_fence,
    /// Flights started for data extents.
    flights_started,
    /// Reads of data extents that joined a flight of another read.
    flights_joined,
    /// Flights started for map nodes (the packs share the tier's flights).
    node_flights_started,
    /// Reads of map nodes that joined a flight of another read.
    node_flights_joined,
    /// Demand requests started beside a lower-class flight (S2).
    demand_races,
    /// Verified extents not inserted: the `gc()` view never inserts.
    inserts_skipped_gc,
    /// Verified extents not inserted: the reader refused them first (R1, R2).
    inserts_skipped_rejected,
    /// Verified extents not inserted: the request was the losing twin of a
    /// raced flight (S2), so the waiters hold the other request's bytes.
    inserts_skipped_twin,
    /// Verified extents not inserted: the segment was deleted or the tier
    /// reset meanwhile (N11, S8a).
    inserts_skipped_stale,
    /// Inventory sizes that were wrong and were corrected (S6b).
    sizes_corrected,
    /// Footers that were taken from a sidecar.
    footer_sidecar_hits,
    /// Footers that were fetched from the bucket.
    footer_gets,
    /// Footers served from a local container.
    footer_local,
    /// Request tasks that panicked (the flights were freed by their guard).
    flight_tasks_panicked,
    /// Chunks readahead fetched ahead of the guest (M11).
    prefetch_issued,
    /// Prefetched chunks the guest then read.
    prefetch_used,
    /// Prefetched chunks that were never read: skipped over, or their stream
    /// ended.
    prefetch_wasted,
    /// Bytes of `prefetch_issued` (logical chunk bytes).
    prefetch_issued_bytes,
    /// Bytes of `prefetch_used`.
    prefetch_used_bytes,
    /// Bytes of `prefetch_wasted`.
    prefetch_wasted_bytes,
}

/// Counts one event.
pub(crate) fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

/// Counts `n` events (bytes).
pub(crate) fn add(c: &AtomicU64, n: u64) {
    c.fetch_add(n, Ordering::Relaxed);
}
