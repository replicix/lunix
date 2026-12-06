//! Multipart uploads through the fault vocabulary: create, part, complete (with
//! `If-None-Match` when asked) and abort are each a request of their own kind.
//! Open uploads are tracked in the bucket; S3's part limits apply at complete.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bytes::{Bytes, BytesMut};
use object_store::path::Path;
use object_store::{MultipartUpload, PutMode, PutOptions, PutPayload, PutResult, UploadPart};

use crate::bucket::lock;
use crate::etag::etag_of_parts;
use crate::oplog::Outcome;
use crate::s3_error::{status_error, Shape};
use crate::script::OpKind;
use crate::store::{Core, Multi};

/// S3 allows at most this many parts.
const MAX_PARTS: usize = 10_000;

/// How a multipart upload completes. `object_store` 0.14 cannot ask for
/// `If-None-Match` on a complete, and the real `AmazonS3` ignores a
/// `CompleteMode` in `PutMultipartOptions::extensions`: that route is a switch
/// of this fake only, so production code must send its own conditional
/// Complete. [`FaultyStore::begin_multipart`](crate::FaultyStore::begin_multipart)
/// is the explicit way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompleteMode {
    /// The object is replaced.
    #[default]
    Overwrite,
    /// `If-None-Match: *`: create only; an existing key answers 412.
    IfNoneMatch,
}

/// An open multipart upload on one handle.
pub struct FaultyUpload {
    core: Arc<Core>,
    location: Path,
    mode: CompleteMode,
    id: u64,
    next: usize,
    closed: bool,
    parts: Arc<Mutex<BTreeMap<usize, Bytes>>>,
}

impl std::fmt::Debug for FaultyUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultyUpload")
            .field("location", &self.location)
            .field("mode", &self.mode)
            .field("parts", &self.next)
            .finish()
    }
}

impl FaultyUpload {
    pub(crate) fn new(core: Arc<Core>, location: Path, mode: CompleteMode, id: u64) -> Self {
        Self {
            core,
            location,
            mode,
            id,
            next: 0,
            closed: false,
            parts: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// The verdict S3 gives a Complete before it writes anything.
    fn verdict(&self) -> Multi {
        let refuse = |status, code| {
            let mut shape = Shape::new("POST", status);
            shape.code = Some(code);
            let err = status_error(self.location.as_ref(), shape, &PutMode::Overwrite);
            Some((err, Outcome::Status(status)))
        };
        let parts = lock(&self.parts);
        let mut reject = None;
        let mut ordered: Vec<&[u8]> = Vec::new();
        if self.closed {
            reject = refuse(404, "NoSuchUpload");
        } else if self.next > MAX_PARTS {
            reject = refuse(400, "InvalidArgument");
        } else {
            for index in 0..self.next {
                match parts.get(&index) {
                    Some(part) => ordered.push(part),
                    None => {
                        reject = refuse(400, "InvalidPart");
                        break;
                    }
                }
            }
            if reject.is_none() {
                let min = self.core.bucket.min_part;
                let small = ordered.split_last().is_some_and(|(_, rest)| {
                    rest.iter()
                        .any(|p| u64::try_from(p.len()).is_ok_and(|l| l < min))
                });
                if small {
                    reject = refuse(400, "EntityTooSmall");
                }
            }
        }
        Multi {
            etag: etag_of_parts(&ordered),
            reject,
        }
    }
}

#[async_trait::async_trait]
impl MultipartUpload for FaultyUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        let index = self.next;
        self.next = self.next.saturating_add(1);
        let core = self.core.clone();
        let location = self.location.clone();
        let parts = self.parts.clone();
        let id = self.id;
        let mut joined = BytesMut::new();
        for chunk in data.iter() {
            joined.extend_from_slice(chunk);
        }
        let joined = joined.freeze();
        Box::pin(async move {
            let staged_in = core.clone();
            core.multipart_part(&location, joined, |bytes| {
                lock(&parts).insert(index, bytes);
                staged_in.bucket.upload_part_staged(id);
            })
            .await
        })
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        let multi = self.verdict();
        let payload = {
            let parts = lock(&self.parts);
            let mut joined = BytesMut::new();
            for part in parts.values() {
                joined.extend_from_slice(part);
            }
            PutPayload::from(joined.freeze())
        };
        let mode = match self.mode {
            CompleteMode::Overwrite => PutMode::Overwrite,
            CompleteMode::IfNoneMatch => PutMode::Create,
        };
        let opts = PutOptions {
            mode,
            ..PutOptions::default()
        };
        let result = self
            .core
            .put(
                OpKind::MultipartComplete,
                &self.location,
                payload,
                opts,
                Some(multi),
            )
            .await;
        // A complete that failed leaves the upload open for a retry.
        if result.is_ok() {
            self.closed = true;
            self.core.bucket.close_upload(self.id);
        }
        result
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        let result = self.core.multipart_abort(&self.location).await;
        if result.is_ok() {
            self.closed = true;
            lock(&self.parts).clear();
            self.core.bucket.close_upload(self.id);
        }
        result
    }
}
