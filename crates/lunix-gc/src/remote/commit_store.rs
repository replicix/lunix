//! `RemoteCommits` (design sections 7 and 8, RC22): `CommitStore` over the
//! local one plus the commit objects the bucket scan found.
//!
//! * `list` is the local commits plus the scanned ids that are not local;
//!   **an incomplete `commits/` scan lists the local ones only and the half
//!   reports it** ([`ScannedCommits::complete`]), so no commit is deleted in
//!   that pass (C10).
//! * `get` falls back to the bucket's **memo** when the local store has no
//!   such commit (a window FULL that only the bucket holds, RC22). The memo
//!   is filled off the coordinator mutex ([`BucketCommits::cached`], M2); a
//!   miss is `NotFound`, so the mark fails closed instead of reading the
//!   bucket under the mutex. The caller authenticates the bytes through the
//!   commit codec, as for any commit.
//! * `put`, `tip`, `delete` and `set_aside` are the local store's: a commit
//!   delete is the local delete, after the remote one.

use std::collections::BTreeMap;
use std::sync::Arc;

use lunix_format::CommitSeq;
use lunix_iface::store::{CommitInfo, CommitStore};
use lunix_iface::{ErrorKind, Result};

/// The commits the bucket scan found.
pub trait ScannedCommits: Send + Sync {
    /// The scanned `commits/` ids with their listed sizes; `None` when the
    /// listing did not finish.
    fn commits(&self) -> Option<BTreeMap<CommitSeq, u64>>;
}

/// The bucket's commit objects by seq, already read (commits are immutable).
pub trait BucketCommits: Send + Sync {
    /// The bytes of commit `seq` if they were read before, off the mutex; no
    /// request is made here.
    fn cached(&self, seq: CommitSeq) -> Option<Vec<u8>>;
}

/// The local commit store plus the scanned commits.
pub struct RemoteCommits {
    local: Arc<dyn CommitStore>,
    scan: Arc<dyn ScannedCommits>,
    bucket: Arc<dyn BucketCommits>,
}

impl std::fmt::Debug for RemoteCommits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteCommits").finish_non_exhaustive()
    }
}

impl RemoteCommits {
    /// Wraps `local`; `scan` lists the bucket, `bucket` serves a read.
    pub fn new(
        local: Arc<dyn CommitStore>,
        scan: Arc<dyn ScannedCommits>,
        bucket: Arc<dyn BucketCommits>,
    ) -> Self {
        Self {
            local,
            scan,
            bucket,
        }
    }
}

impl CommitStore for RemoteCommits {
    fn put(&self, seq: CommitSeq, object: &[u8]) -> Result<()> {
        self.local.put(seq, object)
    }

    fn get(&self, seq: CommitSeq) -> Result<Vec<u8>> {
        match self.local.get(seq) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.bucket.cached(seq).ok_or(lunix_iface::Error::NotFound {
                    what: "commit (not read from the bucket yet)",
                })
            }
            other => other,
        }
    }

    fn list(&self) -> Result<Vec<CommitInfo>> {
        let mut all: BTreeMap<CommitSeq, u64> = self
            .local
            .list()?
            .into_iter()
            .map(|c| (c.seq, c.size_bytes))
            .collect();
        if let Some(scanned) = self.scan.commits() {
            for (seq, size) in scanned {
                all.entry(seq).or_insert(size);
            }
        }
        Ok(all
            .into_iter()
            .map(|(seq, size_bytes)| CommitInfo { seq, size_bytes })
            .collect())
    }

    fn tip(&self) -> Result<Option<CommitSeq>> {
        self.local.tip()
    }

    fn delete(&self, seq: CommitSeq, chain_floor: CommitSeq) -> Result<u64> {
        self.local.delete(seq, chain_floor)
    }

    fn set_aside(&self, seq: CommitSeq) -> Result<()> {
        self.local.set_aside(seq)
    }
}
