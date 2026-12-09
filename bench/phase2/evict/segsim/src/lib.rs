//! segsim: segment-granular cache replay for the M12 ADR-14 revisit.
//!
//! # Model (fixed in advance; the same text is in bench/phase2/evict/RESULTS.md)
//!
//! 1. Chunk sizes 16 KiB and 64 KiB. A cut every 60 s of trace clock.
//! 2. Writes stay dirty and pinned until the cut. At the cut the dirty chunks of
//!    the interval (latest version of each) are appended, in first-write order,
//!    to the open segment. A segment seals at 16 MiB (1024 chunks of 16 KiB or
//!    256 of 64 KiB); footer and compression are ignored. A sealed segment is
//!    synced at its cut, and from then on it is an evictable cache entry.
//! 3. A chunk never written in the trace lives in a base segment laid out by
//!    logical address in 16 MiB groups.
//! 4. A read of a chunk is an access to the segment holding its latest
//!    version. A read of a dirty chunk, or of a chunk in the still open (not
//!    yet sealed, so local and unsynced) segment, is a hit outside the cache.
//!    A request makes one access per distinct segment it touches.
//! 5. Capacity is a share (1, 5, 10 %) of the distinct segments read in the
//!    volume. A volume with fewer than 100 such segments is dropped.
//! 6. Metric: byte miss ratio, request bytes whose segment is not resident
//!    over request bytes read. The fetch bytes (misses x 16 MiB) are also
//!    written.
//! 7. Policies: LRU, S3-FIFO with promotion above 0 ("s3fifo0", the crate) and
//!    above 1 ("s3fifo1", the spike), SIEVE, W-TinyLFU.
//! 8. Scan test: at the trace midpoint, twice the capacity of never reused
//!    segments are read.

pub mod ds;
pub mod gate;
pub mod golden;
pub mod layout;
pub mod policies;
pub mod replay;
pub mod trace;

use std::fmt;
use std::path::PathBuf;

/// Bytes of one segment (`SEGMENT_TARGET` in `lunix-store`).
pub const SEG_BYTES: u64 = 16 << 20;

/// Why a run failed. Every variant stops the run: a partial result must not
/// look like a full one.
#[derive(Debug)]
pub enum SimError {
    Io {
        what: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    Decoder {
        path: PathBuf,
        status: String,
    },
    NoPipe,
    Value(String),
    Usage(String),
}

impl fmt::Display for SimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SimError::Io { what, path, source } => {
                write!(f, "{what} {}: {source}", path.display())
            }
            SimError::Decoder { path, status } => {
                write!(f, "decoder for {} failed: {status}", path.display())
            }
            SimError::NoPipe => write!(f, "decoder has no output pipe"),
            SimError::Value(m) => write!(f, "{m}"),
            SimError::Usage(m) => write!(f, "bad argument: {m}"),
        }
    }
}

impl std::error::Error for SimError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SimError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
