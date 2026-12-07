//! [`RemoteCommitStore`]: the bucket's `commits/` as a read-only
//! [`CommitStore`], so `lunix-fsck` (M15) and import (M13) read the bucket
//! through the code the engine already trusts.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use lunix_format::paths;
use lunix_format::CommitSeq;
use lunix_iface::store::{CommitInfo, CommitStore};
use lunix_iface::{Error, ErrorKind, Result};
use lunix_s3::Backend;

use super::{tip, COMMIT_GET_CAP};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// What a LIST of `commits/` made of its keys.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    /// Commit slots found, ascending, with their sizes.
    pub(crate) commits: Vec<CommitInfo>,
    /// Keys under `commits/` that are not 16 lowercase hex digits (ignored).
    pub(crate) stray: usize,
}

/// Parses the volume-relative key `commits/<commit_seq:016x>`; anything else
/// is `None`: another width, uppercase hex, a suffix, and a nested key such as
/// `commits/tmp/0000000000000040` (LIST is recursive).
pub(crate) fn parse_commit_key(key: &str) -> Option<CommitSeq> {
    let name = key.strip_prefix("commits/")?;
    if name.len() != 16 || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    u64::from_str_radix(name, 16).ok().map(CommitSeq)
}

/// The bucket's commit chain, read only. `put`, `delete` and `set_aside` are
/// `Refused`: nothing outside the claim and the publisher writes `commits/`.
///
/// Commits that were read and authenticated by `verify` are cached for the life
/// of the value: a commit object never changes once created, so a hit is
/// always right. A 404 is never remembered (a retry or a refresh sees the
/// object that has landed since) and neither are bytes that failed
/// authentication. `CommitStore::get` itself reads through the cache but does
/// not fill it.
#[derive(Debug)]
pub struct RemoteCommitStore {
    backend: Backend,
    cache: Mutex<BTreeMap<u64, Vec<u8>>>,
}

impl RemoteCommitStore {
    /// A store over `backend`, which must be scoped to the volume
    /// (`Backend::for_volume`).
    pub fn new(backend: Backend) -> Self {
        Self {
            backend,
            cache: Mutex::new(BTreeMap::new()),
        }
    }

    /// The backend this store reads through.
    pub fn backend(&self) -> &Backend {
        &self.backend
    }

    /// GET commit `seq` from the bucket, bypassing and not filling the cache.
    ///
    /// # Errors
    /// `NotFound`; any other S3 or size failure as the client reports it.
    pub fn fetch(&self, seq: CommitSeq) -> Result<Vec<u8>> {
        let key = self.backend.volume_key(&paths::commit(seq))?;
        let got = self.backend.get(&key, COMMIT_GET_CAP)?;
        Ok(got.body.to_vec())
    }

    /// HEAD of commit `seq`: whether the slot exists.
    ///
    /// # Errors
    /// Anything but a 404.
    pub fn exists(&self, seq: CommitSeq) -> Result<bool> {
        let key = self.backend.volume_key(&paths::commit(seq))?;
        match self.backend.head(&key) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// LISTs `commits/` strictly after `after` (`None`: from the start), all
    /// pages. Keys that are not commit slots are counted and ignored. The
    /// listing is a hint: the caller never decides that a commit exists or is
    /// missing from it.
    ///
    /// # Errors
    /// The client's error for any page.
    pub(crate) fn list_after(&self, after: Option<CommitSeq>) -> Result<Listing> {
        let page = self.backend.asynch().config().list_max;
        let mut cursor = after.map(paths::commit);
        let mut out = Listing::default();
        loop {
            let res = self.backend.list("commits/", cursor.as_deref(), page)?;
            for e in &res.entries {
                match parse_commit_key(&e.key) {
                    Some(seq) => out.commits.push(CommitInfo {
                        seq,
                        size_bytes: e.size,
                    }),
                    None => out.stray = out.stray.saturating_add(1),
                }
            }
            match res.next {
                // A cursor that does not move would loop for ever.
                Some(next) if cursor.as_deref().is_some_and(|c| next.as_str() <= c) => {
                    return Err(Error::Refused {
                        why: "the LIST cursor did not advance",
                    })
                }
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        out.commits.sort_by_key(|c| c.seq);
        out.commits.dedup_by_key(|c| c.seq);
        if out.stray > 0 {
            tracing::warn!(
                stray = out.stray,
                "keys under commits/ that are not commit slots were ignored"
            );
        }
        Ok(out)
    }

    pub(crate) fn cached(&self, seq: CommitSeq) -> Option<Vec<u8>> {
        lock(&self.cache).get(&seq.0).cloned()
    }

    /// Remembers commit bytes that opened through the volume's codec. Bytes
    /// that failed authentication are never cached: a damaged read must not
    /// poison every later read of the same slot.
    pub(crate) fn remember(&self, seq: CommitSeq, bytes: &[u8]) {
        lock(&self.cache).insert(seq.0, bytes.to_vec());
    }

    /// Forgets every cached commit.
    pub fn clear_cache(&self) {
        lock(&self.cache).clear();
    }
}

impl CommitStore for RemoteCommitStore {
    fn put(&self, _seq: CommitSeq, _object: &[u8]) -> Result<()> {
        Err(Error::Refused {
            why: "the remote commit store is read only",
        })
    }

    fn get(&self, seq: CommitSeq) -> Result<Vec<u8>> {
        if let Some(b) = self.cached(seq) {
            return Ok(b);
        }
        self.fetch(seq)
    }

    fn list(&self) -> Result<Vec<CommitInfo>> {
        Ok(self.list_after(None)?.commits)
    }

    /// The tip by the rules of tip discovery (hint, LIST, forward probe). A
    /// volume with no commit is `None`. The commit is not authenticated here.
    fn tip(&self) -> Result<Option<CommitSeq>> {
        match tip::find_tip(self) {
            Ok(t) => Ok(Some(t.seq)),
            Err(super::ChainError::NoCommits) => Ok(None),
            Err(super::ChainError::Store { source, .. }) => Err(source),
            Err(super::ChainError::TipProbeExceeded { .. }) => Err(Error::Refused {
                why: "tip probe exceeded",
            }),
            Err(
                super::ChainError::TipVanished { .. }
                | super::ChainError::ChainGap { .. }
                | super::ChainError::Unauthenticated { .. }
                | super::ChainError::ChainBroken { .. }
                | super::ChainError::AuthorityMoved { .. }
                | super::ChainError::Unsupported { .. }
                | super::ChainError::Rollback { .. }
                | super::ChainError::Fork { .. }
                | super::ChainError::ForkUnverifiable { .. }
                | super::ChainError::EpochBelowPin { .. },
            ) => Err(Error::Refused {
                why: "tip discovery failed",
            }),
        }
    }

    fn delete(&self, _seq: CommitSeq, _chain_floor: CommitSeq) -> Result<u64> {
        Err(Error::Refused {
            why: "the remote commit store is read only",
        })
    }

    fn set_aside(&self, _seq: CommitSeq) -> Result<()> {
        Err(Error::Refused {
            why: "the remote commit store is read only",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_keys_parse_strictly() {
        assert_eq!(
            parse_commit_key("commits/00000000000000ab"),
            Some(CommitSeq(0xab))
        );
        for bad in [
            "commits/00000000000000AB",
            "commits/0000000000000ab",
            "commits/000000000000000ab",
            "commits/",
            "commits/zzzzzzzzzzzzzzzz",
            "commits/00000000000000ab.tmp",
            "00000000000000ab",
            "commits/tmp/00000000000000ab",
            "commits/00000000000000ab/",
            "other/00000000000000ab",
        ] {
            assert_eq!(parse_commit_key(bad), None, "{bad}");
        }
    }
}
