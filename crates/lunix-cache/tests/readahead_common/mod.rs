//! Shared parts of the readahead tests: a rig of a tier over a fault bucket
//! with one built segment, a table resolver, and the latency script.
//!
//! The M10 helpers (`miss_common`) are the base; each test target includes
//! both.
#![allow(dead_code, reason = "every test target uses a different part")]

use std::sync::Arc;
use std::time::Duration;

use lunix_cache::readahead::{Readahead, ReadaheadConfig, Resolver};
use lunix_cache::slab::entry::Key;
use lunix_format::segment::ContainerKind;
use lunix_format::Hint;
use lunix_iface::Result;
use lunix_s3fault::{Calls, Fault, Latency, Select};

use crate::miss_common::real::{build, obj, Built, Fixture};
use crate::miss_common::tier::{hint, sealed, Bed, Opts};

/// Chunk `i` of the volume is extent `i` of one segment; anything else is a
/// hole.
pub struct Table(pub Vec<Hint>);

impl Resolver for Table {
    fn resolve(&self, chunk: u64) -> Result<Option<Hint>> {
        Ok(usize::try_from(chunk)
            .ok()
            .and_then(|i| self.0.get(i))
            .copied())
    }
}

/// Extents per built segment: a segment stays under the multipart threshold
/// at any chunk size the tests use.
pub const PER_SEGMENT: usize = 128;

pub struct Rig {
    pub bed: Bed,
    pub built: Vec<Built>,
    pub ra: Readahead,
    pub cfg: ReadaheadConfig,
}

impl Rig {
    /// A bed on the running (paused-time) runtime with `count` chunks in
    /// segments of [`PER_SEGMENT`] extents seeded in the bucket, and a
    /// readahead over it. Chunk `i` is extent `i % PER_SEGMENT` of segment
    /// `i / PER_SEGMENT`.
    pub async fn new(f: &Fixture, opts: Opts, count: usize, cfg: ReadaheadConfig) -> Self {
        let bed = Bed::here(f, opts);
        let mut built = Vec::new();
        let mut hints = Vec::new();
        let mut left = count;
        while left > 0 {
            let n = left.min(PER_SEGMENT);
            let id = u64::try_from(built.len() + 1).expect("id");
            let b = build(f, ContainerKind::Segment, obj(id), 5 + id, n);
            bed.put(&b).await;
            hints.extend((0..n).map(|i| hint(&b, i)));
            built.push(b);
            left -= n;
        }
        let ra = Readahead::new(&bed.tier, Arc::new(Table(hints)), &bed.handle(), cfg)
            .expect("readahead");
        Self {
            bed,
            built,
            ra,
            cfg,
        }
    }

    pub fn hint(&self, chunk: usize) -> Hint {
        hint(&self.built[chunk / PER_SEGMENT], chunk % PER_SEGMENT)
    }

    /// The sealed bytes of `chunk` as the bucket holds them.
    pub fn sealed(&self, chunk: usize) -> Vec<u8> {
        sealed(&self.built[chunk / PER_SEGMENT], chunk % PER_SEGMENT)
    }

    pub fn key(&self, chunk: usize) -> Key {
        Key::data(&self.hint(chunk))
    }

    /// The guest reads `chunk`: told to readahead, then served by the tier's
    /// demand view.
    pub async fn read(&self, chunk: usize) -> Vec<u8> {
        self.ra.observe(u64::try_from(chunk).expect("chunk"));
        self.bed
            .tier
            .demand()
            .read_extent_async(&self.hint(chunk))
            .await
            .expect("guest read")
            .to_vec()
    }

    /// The guest reads `chunks` in order without waiting for the data: one
    /// observation each, and a look at the issuer every `every` of them so
    /// that its queue never fills (the test, not the code under test, drains
    /// it).
    pub async fn observe_all(&self, chunks: impl IntoIterator<Item = u64>, every: usize) {
        for (n, c) in chunks.into_iter().enumerate() {
            self.ra.observe(c);
            if (n + 1) % every == 0 {
                self.ra.flush().await;
            }
        }
    }

    /// Ends the streams, waits for the requests and for the slab inserts.
    pub async fn settle(&self) {
        self.ra.finish().await;
        self.bed.settle_async().await;
    }
}

/// Every GET of the bucket takes `d` (virtual under paused time).
pub fn latency(bed: &Bed, d: Duration) {
    bed.fault.clear();
    bed.fault.script(
        Select::AnyGet,
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(d)),
    );
}
