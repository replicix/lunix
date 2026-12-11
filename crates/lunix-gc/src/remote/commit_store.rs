//! `RemoteCommits` (design sections 7 and 8, RC22): `CommitStore` over the
//! local one plus the commit objects the bucket scan found.
//!
//! * `list` is the local commits plus the scanned ids that are not local;
//!   **an incomplete `commits/` scan lists the local ones only and the half
//!   reports it** ([`ScannedCommits::complete`]), so no commit is deleted in
//!   that pass (C10).
//! * `get` falls back to the bucket's **memo** when the local store has no
//!   such commit (a window FULL that only the bucket holds, RC22). The memo
//!   is filled off the coordinator mutex ([`BucketCommits::lookup`], M2) and
//!   has three answers ([`BucketRead`], S12): read, absent (a 404) and not
//!   read. "Not read" is an error that is **not** `NotFound` (a reader that
//!   takes `NotFound` as "no such commit" must not take it for a commit that
//!   was only never read), so every reader fails closed, and the read is
//!   asked for on the memo's own thread. The caller authenticates the bytes
//!   through the commit codec, as for any commit.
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

/// What the memo of the bucket's commits holds for one seq (S12).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum BucketRead {
    /// The commit's bytes, read off the mutex.
    Read(Vec<u8>),
    /// The bucket answered 404: there is no such commit. GC asks only for a
    /// commit that was published before it was named (a listing names it, a
    /// roots read names it, or it lies below the tip's `chain_floor`), so a
    /// 404 is a fact and the memo keeps it for the tenure (N18).
    Absent,
    /// Nothing was read yet (or the read failed): no answer either way.
    NotRead,
    /// The thread that reads is gone: no answer will ever come (S16).
    Closed,
}

/// The bucket's commit objects by seq, already read (commits are immutable).
pub trait BucketCommits: Send + Sync {
    /// The memo's answer for commit `seq`. No request is made on the calling
    /// thread; for [`BucketRead::NotRead`] the implementation queues the read
    /// on a thread of its own, so a later call can answer.
    fn lookup(&self, seq: CommitSeq) -> BucketRead;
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
            Err(e) if e.kind() == ErrorKind::NotFound => match self.bucket.lookup(seq) {
                BucketRead::Read(bytes) => Ok(bytes),
                BucketRead::Absent => Err(e),
                // Not `NotFound`: a mark that walks past a commit nobody read
                // would leave its root out (S12).
                BucketRead::NotRead => Err(lunix_iface::Error::Busy {
                    what: "commit not read from the bucket yet",
                }),
                // Not `Busy` (which the engine takes for "nothing to do"):
                // this is a fault the operator must see (S16).
                BucketRead::Closed => Err(lunix_iface::Error::Refused {
                    why: "the thread that reads commits from the bucket is gone",
                }),
            },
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
