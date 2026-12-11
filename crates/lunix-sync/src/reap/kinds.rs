//! `CommitKinds` over the bucket (B4 of review 41; the carried note of 42).
//!
//! The kind rule (EPOCH, TRANSFER, the newest CONFIG and undecodable commits
//! are kept for good) reads the **bucket's** bytes: a returning host can hold
//! another commit at the same seq locally. Its verdict is memoized for the
//! tenure, so what is memoized must be true:
//!
//! * a transport or status error is `Err`, never `Undecodable`;
//! * an authenticated 404 is `Ok(None)`;
//! * a commit that does not open is `Undecodable` only when **two complete
//!   reads return the same bytes** and neither opens. A read that differs from
//!   the next (a damaged transfer, a torn read) or a second read that fails is
//!   `Err`: the commit waits and nothing is memoized. A first bad read followed
//!   by a good one is just the good one.
//!
//! The cost is one more GET for a commit that does not open, which is rare.

use std::sync::Arc;

use lunix_format::{CommitSeq, Epoch};
use lunix_gc::remote::commits::Probe;
use lunix_gc::remote::ports::{CommitKinds, OwnEpoch};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::{Error, ErrorKind, Result};

use crate::chain::{Claimed, RemoteCommitStore};

/// The bucket's commit kinds.
pub struct BucketKinds {
    store: RemoteCommitStore,
    codec: Arc<dyn CommitCodec>,
}

impl std::fmt::Debug for BucketKinds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BucketKinds").finish_non_exhaustive()
    }
}

impl BucketKinds {
    /// Reads through `store` (never its cache) and opens with `codec`.
    pub fn new(store: RemoteCommitStore, codec: Arc<dyn CommitCodec>) -> Self {
        Self { store, codec }
    }

    /// One fresh GET; `Ok(None)` for a 404.
    fn read(&self, seq: CommitSeq) -> Result<Option<Vec<u8>>> {
        match self.store.fetch(seq) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl CommitKinds for BucketKinds {
    fn probe(&self, seq: CommitSeq) -> Result<Option<Probe>> {
        let Some(first) = self.read(seq)? else {
            return Ok(None);
        };
        if let Ok(commit) = self.codec.open_commit(seq, &first) {
            return Ok(Some(Probe::Kind(commit.kind())));
        }
        // The bytes did not open: damaged object, or damaged read? Ask again.
        let Some(second) = self.read(seq)? else {
            // It was there a moment ago and is gone now: not a verdict.
            return Err(Error::Refused {
                why: "the commit vanished between two reads",
            });
        };
        match self.codec.open_commit(seq, &second) {
            Ok(commit) => Ok(Some(Probe::Kind(commit.kind()))),
            Err(_) if first == second => Ok(Some(Probe::Undecodable)),
            Err(_) => Err(Error::Corrupt {
                what: "commit",
                detail: "two reads differ and neither opens",
            }),
        }
    }
}

impl OwnEpoch for Claimed {
    fn epoch(&self) -> Epoch {
        self.token().epoch()
    }
}
