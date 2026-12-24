//! No credential reaches an error or a `Debug` output (plan M3 gate).

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use common::*;
use futures::stream::BoxStream;
use lunix_iface::gc::DeleteFence;
use lunix_s3::{
    AsyncBackend, BackendConfig, BackendSpec, Expect, Lane, LaneStores, LargeBody, ReadClass,
    S3Credentials,
};
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult,
};

const AK: &str = "AKIAREDACTEDTEST123";
const SK: &str = "wJalrSECRETtestKEY/K7MDENG/bPxRfiCYEXAMPLE";
const TOKEN: &str = "FwoGZXIvYXdzEJr//////////SESSIONTOKENVALUE";

fn leaks(text: &str) -> Vec<&'static str> {
    [("access key", AK), ("secret", SK), ("token", TOKEN)]
        .iter()
        .filter(|(_, s)| text.contains(s))
        .map(|(n, _)| *n)
        .collect()
}

/// A store that fails every call with an error text that echoes the
/// credentials, the way a signing library or a proxy might.
struct Leaky {
    status: AtomicU64,
    calls: AtomicU64,
}

impl std::fmt::Debug for Leaky {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Leaky")
    }
}
impl std::fmt::Display for Leaky {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Leaky")
    }
}

impl Leaky {
    fn err(&self, path: &str) -> object_store::Error {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let status = self.status.load(Ordering::Relaxed);
        let text = format!(
            "Error performing GET https://s3.example/{path}?X-Amz-Credential={AK}%2F2026 in 1s - \
             Server returned non-2xx status code: {status} Nope: <Error><Code>AccessDenied</Code>\
             <AWSAccessKeyId>{AK}</AWSAccessKeyId><StringToSign>{SK}</StringToSign>\
             <Token>{TOKEN}</Token></Error>"
        );
        let source: Box<dyn std::error::Error + Send + Sync> = text.into();
        match status {
            404 => object_store::Error::NotFound {
                path: path.into(),
                source,
            },
            403 => object_store::Error::PermissionDenied {
                path: path.into(),
                source,
            },
            412 => object_store::Error::Precondition {
                path: path.into(),
                source,
            },
            409 => object_store::Error::AlreadyExists {
                path: path.into(),
                source,
            },
            _ => object_store::Error::Generic {
                store: "S3",
                source,
            },
        }
    }
}

#[async_trait]
impl ObjectStore for Leaky {
    async fn put_opts(
        &self,
        l: &Path,
        _p: PutPayload,
        _o: PutOptions,
    ) -> object_store::Result<PutResult> {
        Err(self.err(l.as_ref()))
    }
    async fn put_multipart_opts(
        &self,
        l: &Path,
        _o: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        Err(self.err(l.as_ref()))
    }
    async fn get_opts(&self, l: &Path, _o: GetOptions) -> object_store::Result<GetResult> {
        Err(self.err(l.as_ref()))
    }
    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        use futures::StreamExt;
        let me = self.err("batch");
        let _ = locations;
        futures::stream::once(async move { Err(me) }).boxed()
    }
    fn list(&self, _p: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        use futures::StreamExt;
        let e = self.err("list");
        futures::stream::once(async move { Err(e) }).boxed()
    }
    async fn list_with_delimiter(&self, _p: Option<&Path>) -> object_store::Result<ListResult> {
        Err(self.err("list"))
    }
    async fn copy_opts(&self, f: &Path, _t: &Path, _o: CopyOptions) -> object_store::Result<()> {
        Err(self.err(f.as_ref()))
    }
}

fn fence() -> DeleteFence {
    DeleteFence {
        epoch: lunix_format::ids::Epoch(1),
        valid_until: Duration::from_secs(3600),
    }
}

async fn every_method(be: &AsyncBackend, strings: &mut Vec<String>) {
    let key = be.volume_key(&commit_rel(1)).expect("key");
    let body = Bytes::from_static(b"body");
    let mut push = |r: Result<String, lunix_iface::Error>| {
        if let Err(e) = r {
            strings.push(format!("{e}"));
            strings.push(format!("{e:?}"));
            strings.push(format!("{e:#?}"));
        }
    };
    push(be.get(&key, 1 << 20).await.map(|_| String::new()));
    push(
        be.get_range(&key, 0..10, ReadClass::Demand)
            .await
            .map(|_| String::new()),
    );
    push(be.head(&key).await.map(|_| String::new()));
    push(be.list("commits/", None, 10).await.map(|_| String::new()));
    push(
        be.put_create(&key, body.clone(), Lane::Bulk)
            .await
            .map(|_| String::new()),
    );
    push(
        be.put_cas(&key, body.clone(), Expect::Absent)
            .await
            .map(|_| String::new()),
    );
    push(
        be.put_plain(&key, body.clone(), Lane::Flush)
            .await
            .map(|_| String::new()),
    );
    push(be.delete(&key, &fence()).await.map(|_| String::new()));
    let big = 20usize << 20;
    push(
        be.put_large(
            &key,
            LargeBody::Bytes(Bytes::from(vec![1u8; big])),
            u64::try_from(big).expect("fits"),
            lunix_s3::UploadBound::Standard,
            &|| false,
        )
        .await
        .map(|_| String::new()),
    );
}

#[tokio::test(start_paused = true)]
async fn no_credentials_in_any_error_string() {
    let cfg = BackendConfig {
        // A 20 MiB put_large (at most 32 MiB) must go multipart.
        multipart_threshold: 16 << 20,
        call_cap: Duration::from_secs(3),
        ..BackendConfig::default()
    };
    let mut strings: Vec<String> = Vec::new();
    let mut injected = 0u64;
    for status in [400u64, 401, 403, 404, 409, 412, 500, 503] {
        let leaky = Arc::new(Leaky {
            status: AtomicU64::new(status),
            calls: AtomicU64::new(0),
        });
        let be = AsyncBackend::from_stores(
            "leaky",
            PREFIX,
            LaneStores::single(leaky.clone()),
            tokio::runtime::Handle::current(),
            cfg.clone(),
        )
        .expect("backend")
        .for_volume(&volume());
        // Repeat so that the count of injected errors is well above 2000.
        for _ in 0..20 {
            every_method(&be, &mut strings).await;
        }
        injected += leaky.calls.load(Ordering::Relaxed);
        strings.push(format!("{be:?}"));
        strings.push(format!("{:?}", be.config()));
        strings.push(be.stats().summary());
    }
    let creds = S3Credentials {
        access_key_id: AK.into(),
        secret_access_key: SK.into(),
        session_token: Some(TOKEN.into()),
    };
    strings.push(format!("{creds:?}"));
    strings.push(format!("{creds:#?}"));
    let spec: BackendSpec = "s3://bkt-redact/p?region=us-east-1".parse().expect("spec");
    strings.push(format!("{spec:?}"));
    let hits: Vec<_> = strings.iter().filter(|s| !leaks(s).is_empty()).collect();
    println!(
        "redaction (fault store): {injected} injected errors, {} strings checked",
        strings.len()
    );
    assert!(injected >= 2000, "only {injected} errors were injected");
    assert!(!strings.is_empty());
    assert!(
        hits.is_empty(),
        "{} strings leak, first: {:?}",
        hits.len(),
        hits.first()
    );
}

/// The real S3 client against a server that echoes the request's credentials
/// in its error bodies, as AWS, MinIO and versitygw do.
#[tokio::test]
async fn real_client_error_bodies_do_not_leak() {
    let echo = format!(
        "<Error><Code>AccessDenied</Code><Message>denied</Message>\
         <AWSAccessKeyId>{AK}</AWSAccessKeyId><StringToSign>{SK}</StringToSign>\
         <CanonicalRequest>x-amz-security-token:{TOKEN}</CanonicalRequest></Error>"
    );
    let replies: Vec<_> = [403u16, 404, 412, 401, 400]
        .iter()
        .cycle()
        .take(60)
        .map(|s| lunix_s3fault::scripted_http::Reply::with_body(*s, echo.clone()))
        .collect();
    let (endpoint, _seen) = lunix_s3fault::scripted_http::scripted_s3_replies(replies).await;
    let spec = BackendSpec {
        bucket: "bkt-redact".into(),
        prefix: "p".into(),
        region: Some("us-east-1".into()),
        endpoint: Some(endpoint),
        path_style: true,
        allow_http: true,
    };
    let creds = S3Credentials {
        access_key_id: AK.into(),
        secret_access_key: SK.into(),
        session_token: Some(TOKEN.into()),
    };
    eprintln!("real: opening");
    let be = tokio::time::timeout(
        Duration::from_secs(60),
        AsyncBackend::open(
            "real",
            &spec,
            Some(creds),
            tokio::runtime::Handle::current(),
            BackendConfig::default(),
        ),
    )
    .await
    .expect("open did not hang")
    .expect("open")
    .for_volume(&volume());
    eprintln!("real: opened");
    let mut strings = Vec::new();
    let key = be.volume_key(&commit_rel(1)).expect("key");
    for round in 0..8 {
        for (name, fut) in [
            (
                "get",
                Box::pin(async { be.get(&key, 1 << 20).await.map(|_| ()) })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<(), lunix_iface::Error>> + '_>,
                    >,
            ),
            ("head", Box::pin(async { be.head(&key).await.map(|_| ()) })),
            (
                "put_plain",
                Box::pin(async {
                    be.put_plain(&key, Bytes::from_static(b"x"), Lane::Flush)
                        .await
                        .map(|_| ())
                }),
            ),
            (
                "delete",
                Box::pin(async { be.delete(&key, &fence()).await.map(|_| ()) }),
            ),
        ] {
            let t0 = std::time::Instant::now();
            let r = tokio::time::timeout(Duration::from_secs(30), fut)
                .await
                .unwrap_or_else(|_| panic!("{name} hung in round {round}"));
            eprintln!(
                "real: round {round} {name} took {:?}: {:?}",
                t0.elapsed(),
                r.as_ref().map_err(|e| e.to_string())
            );
            if let Err(e) = r {
                strings.push(format!("{e}"));
                strings.push(format!("{e:?}"));
            }
        }
    }
    strings.push(format!("{be:?}"));
    assert!(
        strings.len() >= 10,
        "the server refused most requests: {}",
        strings.len()
    );
    for s in &strings {
        assert!(leaks(s).is_empty(), "leak in {s}");
    }
}
