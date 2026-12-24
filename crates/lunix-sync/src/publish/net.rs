//! The only file of the publisher that sends a request to the bucket.
//!
//! Every call takes a [`Permit`], which only [`Shared::permit`] can mint, and
//! mints one only while the lease says this owner may send (section "Fence
//! gate" of the module docs). A grep test (`publish_fence.rs`) checks that no
//! other file of `publish/` names a Backend write.

use bytes::Bytes;
use lunix_format::CommitSeq;
use lunix_iface::{ErrorKind, Result};
use lunix_s3::{Backend, Created, Lane, LargeBody, MAX_PUT_BYTES};

use super::deps::{Local, ObjRef};
use lunix_format::paths as chain_paths;

/// Permission for one call, minted by the gate immediately before it.
#[must_use = "a permit is for exactly one call"]
#[derive(Debug)]
pub(crate) struct Permit(());

impl Permit {
    pub(crate) fn mint() -> Self {
        Self(())
    }
}

/// The calls the publisher makes.
#[derive(Clone, Debug)]
pub(crate) struct Net {
    backend: Backend,
}

impl Net {
    pub(crate) fn new(backend: Backend) -> Self {
        Self { backend }
    }

    /// The largest body sent as one create-only PUT.
    fn threshold(&self) -> u64 {
        let t = self.backend.asynch().config().multipart_threshold;
        t.min(MAX_PUT_BYTES)
    }

    /// True when the object goes through `put_large` (not create-only: the
    /// caller HEADs first, S-3).
    pub(crate) fn is_large(&self, len: u64) -> bool {
        len > self.threshold()
    }

    /// HEAD: the size, or `None` for a 404.
    pub(crate) fn head(&self, _p: Permit, obj: ObjRef) -> Result<Option<u64>> {
        let key = self.backend.volume_key(&obj.key()?)?;
        match self.backend.head(&key) {
            Ok(info) => Ok(Some(info.size)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Create-only PUT of a segment, pack, run or evidence object. A large
    /// upload ends early once `stop` is true ([`lunix_s3::is_stopped`]).
    pub(crate) fn put_object(
        &self,
        _p: Permit,
        obj: ObjRef,
        local: Local,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Created> {
        let key = self.backend.volume_key(&obj.key()?)?;
        let len = local.len();
        match local {
            Local::Bytes(b) if len <= self.threshold() => {
                self.backend.put_create(&key, b, Lane::Bulk)
            }
            Local::Bytes(b) => {
                self.backend
                    .put_large(&key, LargeBody::Bytes(b), len, obj.upload_bound(), stop)
            }
            Local::File { path, len } => {
                self.backend
                    .put_large(&key, LargeBody::File(path), len, obj.upload_bound(), stop)
            }
        }
    }

    /// Create-only PUT of `commits/<seq>`, the exact local bytes, flush lane.
    pub(crate) fn put_commit(&self, _p: Permit, seq: CommitSeq, bytes: &[u8]) -> Result<Created> {
        let key = self.backend.volume_key(&chain_paths::commit(seq))?;
        self.backend
            .put_create(&key, Bytes::copy_from_slice(bytes), Lane::Flush)
    }

    /// GET of `commits/<seq>`, `None` for a 404.
    pub(crate) fn get_commit(&self, _p: Permit, seq: CommitSeq) -> Result<Option<Vec<u8>>> {
        let key = self.backend.volume_key(&chain_paths::commit(seq))?;
        match self.backend.get(&key, crate::chain::COMMIT_GET_CAP) {
            Ok(g) => Ok(Some(g.body.to_vec())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// HEAD of `commits/<seq>`: whether the slot is taken.
    pub(crate) fn commit_exists(&self, _p: Permit, seq: CommitSeq) -> Result<bool> {
        let key = self.backend.volume_key(&chain_paths::commit(seq))?;
        match self.backend.head(&key) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The advisory `head`.
    pub(crate) fn put_head(&self, _p: Permit, seq: CommitSeq) -> Result<()> {
        crate::chain::publish_head(&self.backend, seq)
    }
}
