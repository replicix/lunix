//! The named provider cells of M4: one `lunix doctor` run each against AWS S3
//! Standard and OVH Object Storage (plan 02, "Test backends and credentials").
//! Ignored by default and env-gated: the bucket, region and credentials come
//! from `LUNIX_S3_<AWS|OVH>_{BUCKET,ENDPOINT,REGION,PATH_STYLE,ACCESS_KEY_ID,
//! SECRET_ACCESS_KEY,SESSION_TOKEN}`, never from a file or a command line.
//! Without them a cell prints `skipped: no credentials` and passes. Each run
//! writes only under `lunix-p2-doctor-<cell>/` of the bucket and removes it.

use std::sync::Arc;

use lunix_iface::clock::{Clock, SystemClock};
use lunix_s3::doctor::{run, Options, Target, Verdict};
use lunix_s3::BackendSpec;

async fn cell(name: &str) {
    let var = |k: &str| std::env::var(k).ok();
    let creds = BackendSpec::credentials_from_env(name, var).expect("a consistent credential pair");
    let spec = BackendSpec::from_env(name, var);
    let (Some(creds), Ok(mut spec)) = (creds, spec) else {
        eprintln!("skipped: no credentials ({name})");
        return;
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    spec.prefix = format!("lunix-p2-doctor-{}/{stamp:x}", name.to_ascii_lowercase());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let target = Target::open(&spec, Some(creds), clock)
        .await
        .expect("open the target");
    let report = run(&target, &Options::default()).await;
    eprintln!("== {name}\n{}", report.table());
    assert_eq!(
        report.verdict,
        Verdict::Authority,
        "{name}: {:#?}",
        report.checks
    );
    assert!(
        report.requests <= 400,
        "{name}: {} requests",
        report.requests
    );
}

#[tokio::test]
#[ignore = "provider cell: needs LUNIX_S3_AWS_* credentials"]
async fn aws_s3_standard_cell() {
    cell("AWS").await;
}

#[tokio::test]
#[ignore = "provider cell: needs LUNIX_S3_OVH_* credentials"]
async fn ovh_object_storage_cell() {
    cell("OVH").await;
}
