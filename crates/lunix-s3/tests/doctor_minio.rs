//! `lunix doctor` against a real S3 server: a local MinIO, unversioned and
//! versioned bucket (plan M4 gate). Ignored by default; run with `--ignored`
//! and the `LUNIX_S3_TEST_*` variables of `tools/minio.sh env`. Without them
//! each test prints `SKIP:` and returns. Nothing here prints a credential.

use std::sync::Arc;

use futures::TryStreamExt;
use lunix_iface::clock::{Clock, SystemClock};
use lunix_s3::doctor::{run, Check, Options, RawProbe, RawS3, Report, Status, Target, Verdict};
use lunix_s3::{BackendSpec, S3Credentials};
use object_store::aws::AmazonS3Builder;
use object_store::path::Path;
use object_store::ObjectStore;

struct Env {
    endpoint: String,
    buckets: [(&'static str, String); 2],
    region: String,
    creds: S3Credentials,
}

fn env() -> Option<Env> {
    let get = |k: &str| {
        std::env::var(format!("LUNIX_S3_TEST_{k}"))
            .ok()
            .filter(|v| !v.is_empty())
    };
    let (Some(endpoint), Some(b), Some(vb), Some(ak), Some(sk)) = (
        get("ENDPOINT"),
        get("BUCKET"),
        get("VBUCKET"),
        get("ACCESS_KEY_ID"),
        get("SECRET_ACCESS_KEY"),
    ) else {
        eprintln!(
            "SKIP: LUNIX_S3_TEST_* is not set (run tools/minio.sh start, then source its env file)"
        );
        return None;
    };
    Some(Env {
        endpoint,
        buckets: [("unversioned", b), ("versioned", vb)],
        region: get("REGION").unwrap_or_else(|| "us-east-1".into()),
        creds: S3Credentials {
            access_key_id: ak,
            secret_access_key: sk,
            session_token: None,
        },
    })
}

fn spec(e: &Env, bucket: &str) -> BackendSpec {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    BackendSpec {
        bucket: bucket.into(),
        prefix: format!("lunix-p2-doctortest/{t:x}-{}", std::process::id()),
        region: Some(e.region.clone()),
        endpoint: Some(e.endpoint.clone()),
        path_style: true,
        allow_http: true,
    }
}

fn check<'a>(r: &'a Report, name: &str) -> &'a Check {
    r.checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no check named {name:?}"))
}

/// Runs the doctor on one bucket and checks that nothing of it is left: no
/// current object under the run's directory and no open multipart upload.
async fn one(e: &Env, kind: &str, bucket: &str, opts: Options) -> Report {
    let spec = spec(e, bucket);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let target = Target::open(&spec, Some(e.creds.clone()), clock.clone())
        .await
        .expect("open the target");
    let report = run(&target, &opts).await;
    eprintln!("== {kind} bucket\n{}", report.table());
    let store = AmazonS3Builder::new()
        .with_endpoint(&e.endpoint)
        .with_bucket_name(bucket)
        .with_region(&e.region)
        .with_access_key_id(&e.creds.access_key_id)
        .with_secret_access_key(&e.creds.secret_access_key)
        .with_allow_http(true)
        .with_virtual_hosted_style_request(false)
        .build()
        .expect("a listing client");
    let left: Vec<_> = store
        .list(Some(&Path::from(spec.prefix.as_str())))
        .try_collect()
        .await
        .expect("list the prefix");
    assert!(left.is_empty(), "{kind}: objects left: {left:?}");
    let raw = RawS3::new(&spec, e.creds.clone(), clock).expect("a signed client");
    let open = raw
        .open_uploads(&format!("{}/", spec.prefix))
        .await
        .expect("list open uploads");
    assert!(open.is_empty(), "{kind}: open uploads left: {open:?}");
    report
}

#[tokio::test]
#[ignore = "needs MinIO: tools/minio.sh start and its LUNIX_S3_TEST_* variables"]
async fn doctor_passes_on_unversioned_and_versioned_minio() {
    let Some(e) = env() else { return };
    for (kind, bucket) in &e.buckets {
        let r = one(&e, kind, bucket, Options::default()).await;
        assert_eq!(r.verdict, Verdict::Authority, "{kind}: {:#?}", r.checks);
        assert_eq!(r.exit_code, 0, "{kind}");
        assert!(r.requests <= 400, "{kind}: {} requests", r.requests);
        assert!(r.bytes <= 64 * 1024 * 1024, "{kind}: {} bytes", r.bytes);
        // MinIO never answers 409: information, not a failure.
        let c = check(&r, "409 ConditionalRequestConflict");
        assert_eq!(c.status, Status::Info);
        assert!(c.detail.contains("not observed"), "{kind}: {c:?}");
        // The clock is the host's own: measured, within the warning threshold.
        let skew = r.skew.as_ref().expect("the skew was measured");
        assert!(skew.median_ms.abs() < 5_000, "{kind}: {skew:?}");
        assert_eq!(r.sizes.len(), 4, "{kind}");
        assert!(r.parallel.is_some(), "{kind}");
        let cc = check(&r, "conditional CompleteMultipartUpload");
        assert_eq!(cc.status, Status::Info, "{kind}: {cc:?}");
    }
}

#[tokio::test]
#[ignore = "needs MinIO: tools/minio.sh start and its LUNIX_S3_TEST_* variables"]
async fn doctor_thorough_passes_on_minio() {
    let Some(e) = env() else { return };
    let (kind, bucket) = &e.buckets[0];
    let opts = Options {
        thorough: true,
        budget: None,
    };
    let r = one(&e, kind, bucket, opts).await;
    assert_eq!(r.verdict, Verdict::Authority, "{:#?}", r.checks);
    assert!(r.requests <= 10_000 && r.bytes <= 3_000_000_000);
    let swap = check(&r, "8-way concurrent If-Match swap");
    assert!(swap.detail.starts_with("100/100 rounds"), "{swap:?}");
    assert_eq!(r.sizes.len(), 5);
}
