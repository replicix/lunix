//! Multipart uploads through the fault vocabulary: create, part, complete (with
//! `If-None-Match` when asked) and abort are each a request of their own kind.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use bytes::{Bytes, BytesMut};
use object_store::path::Path;
use object_store::{MultipartUpload, PutMode, PutOptions, PutPayload, PutResult, UploadPart};

use crate::bucket::lock;
use crate::s3_error::invalid_part;
use crate::script::OpKind;
use crate::store::Core;

/// How a multipart upload completes. `object_store` 0.14 cannot ask for
/// `If-None-Match` on a complete, so the store reads it from
/// `PutMultipartOptions::extensions` (insert a `CompleteMode`), or take it from
/// [`FaultyStore::begin_multipart`](crate::FaultyStore::begin_multipart).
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
    next: usize,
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
    pub(crate) fn new(core: Arc<Core>, location: Path, mode: CompleteMode) -> Self {
        Self {
            core,
            location,
            mode,
            next: 0,
            parts: Arc::new(Mutex::new(BTreeMap::new())),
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
        let mut joined = BytesMut::new();
        for chunk in data.iter() {
            joined.extend_from_slice(chunk);
        }
        let joined = joined.freeze();
        Box::pin(async move {
            core.multipart_part(&location, joined, |bytes| {
                lock(&parts).insert(index, bytes);
            })
            .await
        })
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        let payload = {
            let parts = lock(&self.parts);
            let mut joined = BytesMut::new();
            for index in 0..self.next {
                let Some(part) = parts.get(&index) else {
                    return Err(invalid_part());
                };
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
        self.core
            .put(OpKind::MultipartComplete, &self.location, payload, opts)
            .await
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        lock(&self.parts).clear();
        self.core.multipart_abort(&self.location).await
    }
}
