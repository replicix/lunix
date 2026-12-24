//! The seams the publisher is built from. Small, publisher-owned traits: the
//! engine (M8) and the tests implement them; none needs an iface change.

use std::collections::HashSet;
use std::path::PathBuf;

use bytes::Bytes;
use lunix_format::paths;
use lunix_format::{CommitSeq, Epoch, ObjId};
use lunix_iface::{Error, Result};
use lunix_s3::{UploadBound, MAX_PUT_BYTES};

/// A bucket object the publisher uploads from a local sealed file.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum ObjRef {
    /// `segments/<seg>`.
    Segment(ObjId),
    /// `map/<pack>`.
    MapPack(ObjId),
    /// `index/<run>`.
    IndexRun(ObjId),
    /// `gc/<pass>` evidence.
    Evidence(u64),
}

impl ObjRef {
    /// The bucket-relative key (the only place a key is built).
    ///
    /// # Errors
    /// `Invalid` for pass 0.
    pub fn key(self) -> Result<String> {
        match self {
            Self::Segment(id) => Ok(paths::segment(id)),
            Self::MapPack(id) => Ok(paths::map_pack(id)),
            Self::IndexRun(id) => Ok(paths::index_run(id)),
            Self::Evidence(p) => {
                paths::gc_pass(p).map_err(|_| Error::invalid("gc pass numbers start at 1"))
            }
        }
    }

    /// The size bound of an upload of this object, the one place that decides
    /// it. Index merges and map packs have no size bound; everything else
    /// stays within the bound the remote grace floor is built on.
    pub fn upload_bound(self) -> UploadBound {
        match self {
            Self::MapPack(_) | Self::IndexRun(_) => UploadBound::Multipart,
            Self::Segment(_) | Self::Evidence(_) => UploadBound::Standard,
        }
    }

    /// The epoch the object id carries (`None` for evidence).
    pub fn id_epoch(self) -> Option<u64> {
        match self {
            Self::Segment(id) | Self::MapPack(id) | Self::IndexRun(id) => Some(id.epoch()),
            Self::Evidence(_) => None,
        }
    }
}

/// Whether an object of `len` bytes is uploaded from its file
/// ([`Local::File`]) and not from memory.
pub(crate) fn file_backed(len: u64) -> bool {
    len > MAX_PUT_BYTES
}

/// A sealed local object, ready to upload.
#[derive(Clone, Debug)]
pub enum Local {
    /// In memory.
    Bytes(Bytes),
    /// A file of `len` bytes (read part by part by the client).
    File {
        /// Where.
        path: PathBuf,
        /// Its length.
        len: u64,
    },
}

impl Local {
    /// Length in bytes.
    pub fn len(&self) -> u64 {
        match self {
            Self::Bytes(b) => u64::try_from(b.len()).unwrap_or(u64::MAX),
            Self::File { len, .. } => *len,
        }
    }

    /// True for an empty object.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Reads sealed local files as the bytes that upload verbatim (D9).
///
/// A missing object is `NotFound`, which the publisher treats as fatal for
/// the volume (never as a skip): the `Unpublished` pin and M12's rule make it
/// impossible.
pub trait LocalObjects: Send + Sync {
    /// The size of the sealed file.
    ///
    /// # Errors
    /// `NotFound` when it is gone, `Io` otherwise.
    fn len(&self, obj: ObjRef) -> Result<u64>;

    /// The sealed file; [`Local::File`] for one above
    /// [`lunix_s3::MAX_PUT_BYTES`], which is never read whole.
    ///
    /// # Errors
    /// As [`len`](Self::len).
    fn open(&self, obj: ObjRef) -> Result<Local>;
}

/// The whole-file check of a sealed local object before a repair PUT.
///
/// The PUT is create-only: a body that fails to verify would stay on the
/// bucket for good. The check opens the footer and hashes the extent region
/// (`seg_hash`) end to end, the way `lunixd check` does.
pub trait LocalVerify: Send + Sync {
    /// Verifies the sealed local file of `obj` whole.
    ///
    /// # Errors
    /// `NotFound` when there is no local file, `Corrupt` or `Auth` when it
    /// does not verify, `Io` for a read that failed (retried by the caller).
    fn verify(&self, obj: ObjRef) -> Result<()>;
}

/// The default check: refuses everything, so a publisher nobody gave a real
/// check never PUTs an unverified body (fail closed).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoVerify;

impl LocalVerify for NoVerify {
    fn verify(&self, _obj: ObjRef) -> Result<()> {
        Err(Error::Unsupported {
            what: "no whole-file check of local objects is installed",
        })
    }
}

/// What the publisher tells the daemon's audit log about a repair. The keys
/// are bucket-relative (`segments/<id>`): no URL, no credential, nothing of
/// the bucket's address.
pub trait RepairEvents: Send + Sync {
    /// A referenced object was put back from its local copy.
    fn put(&self, key: &str);
    /// A referenced object has no copy left to put back (publication halts).
    fn lost(&self, key: &str);
}

/// The default: nobody listens.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoRepairEvents;

impl RepairEvents for NoRepairEvents {
    fn put(&self, _key: &str) {}
    fn lost(&self, _key: &str) {}
}

/// Which bucket objects the publisher must not trust to be on the bucket.
///
/// An object whose DELETE was sent (or may have been: the condemned list, the
/// tier's delete marks) and that a FULL names again has its local file as the
/// last copy. The publisher treats it as not present, so the next FULL re-PUTs
/// it before naming it.
pub trait Distrusted: Send + Sync {
    /// The part of `objs` whose bucket copy cannot be trusted. One call per
    /// FULL, so a probe may read a file once for the whole batch.
    fn distrusted(&self, objs: &[ObjRef]) -> HashSet<ObjRef>;
}

/// The default probe: nothing is distrusted.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct TrustAll;

impl Distrusted for TrustAll {
    fn distrusted(&self, _objs: &[ObjRef]) -> HashSet<ObjRef> {
        HashSet::new()
    }
}

/// Journal bytes admitted since this attach (monotone). M8 implements it over
/// the journal admission counter; `CommitPublished::bytes_admitted` is taken
/// from the same counter.
pub trait AdmittedBytes: Send + Sync {
    /// Bytes admitted so far.
    fn admitted(&self) -> u64;
}

/// A test hook at each durable step, as `ClaimPoints` is for the claim: the
/// process-level `crashpoint!` of the same name is compiled out unless the
/// `crashpoints` feature is on. `Err` makes the publisher die at once: no
/// further request leaves, as if the process had been killed there.
pub trait PublishPoints: Send + Sync {
    /// Called at the named point.
    ///
    /// # Errors
    /// Whatever the injected fault is.
    fn hit(&self, name: &'static str) -> Result<()>;
}

/// The hook of a real run: never fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NoPoints;

impl PublishPoints for NoPoints {
    fn hit(&self, _name: &'static str) -> Result<()> {
        Ok(())
    }
}

/// `state/sync`: the publication hint (FZ4, local only, rebuildable).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SyncHint {
    /// The lease epoch of the attach that wrote it.
    pub epoch: Epoch,
    /// The newest commit confirmed on the authority.
    pub tip: CommitSeq,
    /// BLAKE3 of that commit's stored bytes.
    pub tip_hash: [u8; 32],
    /// The newest `gc/<pass>` evidence object uploaded.
    pub evidence_high: u64,
}
