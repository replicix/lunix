//! `lunix doctor s3://...`: probes of a bucket's semantics (plan 02, M4).
//!
//! The doctor decides whether a bucket may be an **authority** and what its
//! latency and throughput are. It runs in the caller's process with the
//! caller's credentials, writes only under `lunix-doctor/<run-id>/` of the
//! backend prefix and removes everything it wrote, open multipart uploads
//! included. A run is bounded: at most 400 requests and 64 MiB by default, the
//! P0.10 caps (10 000 requests, 3 GB) with `thorough`.
//!
//! The checks reuse `replicix_objcas::preflight` and
//! `replicix_objcas::probe::probe_cas_semantics`, then add race rounds with a
//! torn-read check, ranged GET, read-your-write by GET and LIST, multipart,
//! clock skew against the bucket's `Date` header, and latency and throughput
//! per object size. A conditional `CompleteMultipartUpload` is probed and
//! reported only (`object_store` cannot send it, so it is hand-signed);
//! phase 2 relies on none. The verdict is [`Verdict`]; its exit code is 0
//! (authority-capable), 1 (with warnings) or 2 (not capable, mirror-only, or
//! the run could not finish).
//!
//! A single `delete` of the real client is a bulk `POST /?delete`, which
//! answers 200 for a missing key: the doctor infers nothing about a single
//! DELETE from it.

mod meter;
mod probes;
mod raw;
mod report;

use std::sync::Arc;

use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::Error;
use object_store::aws::AwsCredential;
use object_store::{ClientOptions, CredentialProvider, ObjectStore, StaticCredentialProvider};

use crate::error::io_failure;
use crate::spec::{BackendSpec, S3Credentials};

pub use meter::Budget;
pub use raw::{CondComplete, PendingUpload, RawError, RawProbe, RawS3};
pub use report::{Check, ParallelRow, Report, SizeRow, Skew, Status, Verdict};

/// What a run is asked to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// The P0.10 sweep and caps instead of the default run.
    pub thorough: bool,
    /// A smaller budget than the run's own (a test of the fail-closed rule);
    /// `None` keeps the plan's.
    pub budget: Option<Budget>,
}

/// A bucket to probe.
pub struct Target {
    pub(crate) store: Arc<dyn ObjectStore>,
    pub(crate) prefix: String,
    pub(crate) raw: Option<Arc<dyn RawProbe>>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) label: String,
}

impl Target {
    /// A target over any store (the fault store in tests). `prefix` is the
    /// backend's key prefix, `raw` the hand-signed side (`None`: the skew and
    /// the conditional complete are not probed), `clock` the local wall clock
    /// the skew is measured against. `label` names the bucket in the report.
    pub fn new(
        store: Arc<dyn ObjectStore>,
        prefix: &str,
        raw: Option<Arc<dyn RawProbe>>,
        clock: Arc<dyn Clock>,
        label: &str,
    ) -> Self {
        Self {
            store,
            prefix: prefix.trim_matches('/').to_string(),
            raw,
            clock,
            label: label.to_string(),
        }
    }

    /// The real S3 client for `spec`. `creds` of `None` leaves them to the AWS
    /// chain; the signed side (skew, conditional complete) then has none.
    pub async fn open(
        spec: &BackendSpec,
        creds: Option<S3Credentials>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        let raw: Option<Arc<dyn RawProbe>> = match &creds {
            Some(c) => {
                let raw =
                    RawS3::new(spec, c.clone(), clock.clone()).map_err(|_| Error::Refused {
                        why: "the signed client could not be set up",
                    })?;
                Some(Arc::new(raw))
            }
            None => None,
        };
        let supplied = creds.map(|c| {
            let provider: Arc<dyn CredentialProvider<Credential = AwsCredential>> =
                Arc::new(StaticCredentialProvider::new(AwsCredential {
                    key_id: c.access_key_id,
                    secret_key: c.secret_access_key,
                    token: c.session_token,
                }));
            (provider, "supplied".to_string())
        });
        let setup = |transient: bool| {
            io_failure(
                "open",
                &spec.bucket,
                None,
                None,
                "client setup failed",
                transient,
            )
        };
        let (builder, _resolution) =
            replicix_objcas::amazon_s3_builder_resolved_with(&spec.bucket, supplied)
                .await
                .map_err(|e| match e {
                    replicix_objcas::Error::AwsCredentials(_) => Error::Refused {
                        why: "no usable S3 credentials",
                    },
                    _ => setup(false),
                })?;
        let mut builder = replicix_objcas::configure_s3_client(builder)
            .with_virtual_hosted_style_request(!spec.path_style);
        if let Some(region) = &spec.region {
            builder = builder.with_region(region);
        }
        if let Some(endpoint) = &spec.endpoint {
            builder = builder.with_endpoint(endpoint);
        }
        // `with_client_options` replaces the builder's options: allow_http again.
        let store = builder
            .with_client_options(ClientOptions::new().with_allow_http(spec.allow_http))
            .build()
            .map_err(|_| setup(false))?;
        let label = format!("s3://{}/{}", spec.bucket, spec.prefix);
        Ok(Self::new(Arc::new(store), &spec.prefix, raw, clock, &label))
    }
}

/// Runs every probe against `target` and returns what was found. Never fails:
/// what cannot run is a check of the report and the verdict says so.
pub async fn run(target: &Target, opts: &Options) -> Report {
    probes::run(target, opts).await
}

/// [`run`] for a caller without a runtime (the `lunix doctor` command): opens
/// the target and runs on a runtime of its own.
pub fn run_blocking(
    spec: &BackendSpec,
    creds: Option<S3Credentials>,
    opts: &Options,
) -> Result<Report, Error> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(Error::Io)?;
    rt.block_on(async {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let target = Target::open(spec, creds, clock).await?;
        Ok(run(&target, opts).await)
    })
}
