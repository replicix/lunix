//! A thread-kind probe on every bucket call (M16 run K, design section 9):
//! the store behind a host's clients that notes the name of the thread of each
//! call and keeps the ones made on a queue thread (`lunix-q<N>`, the name the
//! ublk layer gives its queue threads and the stack tests give the thread that
//! plays one). A queue thread never calls the bucket: a call from one blocks
//! it for as long as the bucket takes.
//!
//! The clients call their store from the thread that called them (the
//! blocking facade enters the runtime on it), so the name read at the store is
//! the caller's. [`HostBucket::with_thread_probe`](super::HostBucket) wraps
//! the store of every client the host builds.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

use crate::lock;

/// The prefix of a queue thread's name (`lunix-q0`, `lunix-q1`, ...). The
/// engine's read helpers are `lunix-read-<n>`: not queue threads.
pub const QUEUE_THREAD_PREFIX: &str = "lunix-q";

/// What the probe saw.
#[derive(Debug, Default)]
pub struct ThreadProbe {
    calls: AtomicU64,
    on_queue: Mutex<Vec<String>>,
}

impl ThreadProbe {
    /// A probe that has seen nothing.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Bucket calls seen on any thread (a probe that saw none proves nothing).
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    /// The calls made on a queue thread: `"<op> <key> on <thread>"`.
    pub fn on_queue_threads(&self) -> Vec<String> {
        lock(&self.on_queue).clone()
    }

    fn note(&self, op: &str, path: Option<&Path>) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let cur = std::thread::current();
        if let Some(name) = cur.name().filter(|n| n.starts_with(QUEUE_THREAD_PREFIX)) {
            let key = path.map_or_else(String::new, ToString::to_string);
            lock(&self.on_queue).push(format!("{op} {key} on {name}"));
        }
    }
}

/// The store the probe sits in front of.
pub(super) struct Probed {
    inner: Arc<dyn ObjectStore>,
    probe: Arc<ThreadProbe>,
}

impl Probed {
    pub(super) fn wrap(
        inner: Arc<dyn ObjectStore>,
        probe: Arc<ThreadProbe>,
    ) -> Arc<dyn ObjectStore> {
        Arc::new(Self { inner, probe })
    }
}

impl fmt::Debug for Probed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Probed")
    }
}

impl fmt::Display for Probed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Probed")
    }
}

#[async_trait]
impl ObjectStore for Probed {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.probe.note("put", Some(location));
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.probe.note("multipart", Some(location));
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.probe.note("get", Some(location));
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.probe.note("delete", None);
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.probe.note("list", prefix);
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.probe.note("list", prefix);
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.probe.note("copy", Some(to));
        self.inner.copy_opts(from, to, options).await
    }
}

#[cfg(test)]
mod tests {
    use lunix_iface::clock::SystemClock;

    use super::*;
    use crate::bucket::{BackendFactory, BackendKind};
    use crate::testsupport::{HostId, TestBucket};

    /// The probe's own control: it sees a call, names a queue thread's call and
    /// not a worker's.
    #[test]
    fn the_probe_names_the_calls_of_a_queue_thread_only() {
        let bucket = TestBucket::new();
        let (host, probe) = bucket.host(HostId(0)).with_thread_probe();
        let be = host
            .open(
                "main",
                "s3://test-bucket/vol",
                BackendKind::Data,
                Arc::new(SystemClock),
            )
            .expect("a client");
        let be = be.for_volume(&crate::stack::new_uuid().expect("a uuid"));
        let key = be
            .volume_key(&lunix_format::paths::lease())
            .expect("a key under the prefix");
        // A plain thread.
        let _ = be.head(&key);
        assert!(probe.calls() > 0, "the probe saw the call");
        assert_eq!(probe.on_queue_threads(), Vec::<String>::new());
        // A queue thread: every kind of call the clients make is named, not
        // only HEAD (a hedged or spawned GET would show a worker's name, so
        // the control must see the caller's for each).
        let be2 = be.clone();
        let key2 = key.clone();
        std::thread::Builder::new()
            .name("lunix-q3".into())
            .spawn(move || {
                let _ = be2.head(&key2);
                let _ = be2.get(&key2, 1 << 20);
                let _ = be2.put_plain(&key2, vec![1u8].into(), lunix_s3::Lane::Flush);
                let _ = be2.list("commits/", None, 10);
                let fence = lunix_iface::gc::DeleteFence {
                    epoch: lunix_format::Epoch(1),
                    valid_until: std::time::Duration::from_secs(3600),
                };
                let _ = be2.delete(&key2, &fence);
            })
            .expect("a thread")
            .join()
            .expect("joined");
        let seen = probe.on_queue_threads();
        // A HEAD is a `get_opts` of the store, so it shows as a get: five
        // calls, four kinds, each under the queue thread's name.
        assert_eq!(seen.len(), 5, "{seen:?}");
        for op in ["get", "put", "list", "delete"] {
            assert!(
                seen.iter()
                    .any(|s| s.starts_with(op) && s.contains("lunix-q3")),
                "no {op} named: {seen:?}"
            );
        }
        let named = seen.len();
        // A read helper is not a queue thread.
        let be3 = be.clone();
        std::thread::Builder::new()
            .name("lunix-read-1".into())
            .spawn(move || {
                let _ = be3.head(&key);
            })
            .expect("a thread")
            .join()
            .expect("joined");
        assert_eq!(probe.on_queue_threads().len(), named);
    }
}
