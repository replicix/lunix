//! `lunix doctor` against the fault store's provider presets (plan M4 gate).
//! The hand-signed side of the doctor (skew, conditional complete) is played by
//! `FakeRaw`, which speaks to the same bucket through the fault store, so these
//! tests approximate the signed requests but run every other probe for real.

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt;
use lunix_format::TimeMs;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_s3::doctor::{
    run, Budget, CondComplete, Options, PendingUpload, RawError, RawProbe, Report, Status, Target,
    Verdict,
};
use lunix_s3fault::{Bucket, CompleteMode, FaultyStore, Preset};
use object_store::path::Path;
use object_store::{MultipartUpload, ObjectStore, ObjectStoreExt, PutPayload};

const T0: u64 = 1_800_000_000_000;
const MIB: u64 = 1024 * 1024;

struct FakeRaw {
    store: Arc<FaultyStore>,
    bucket: Arc<Bucket>,
    /// The bucket's clock, as the `Date` header would show it.
    server: Arc<ManualClock>,
}

impl std::fmt::Debug for FakeRaw {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FakeRaw")
    }
}

fn status_of(e: &object_store::Error) -> u16 {
    match e {
        object_store::Error::Precondition { .. } | object_store::Error::AlreadyExists { .. } => 412,
        object_store::Error::NotImplemented { .. } => 501,
        other => replicix_objcas::cas::http_status(other).unwrap_or(500),
    }
}

impl FakeRaw {
    async fn one(&self, key: &str) -> Result<u16, RawError> {
        let mut up = self
            .store
            .begin_multipart(&Path::from(key), CompleteMode::IfNoneMatch)
            .await
            .map_err(|e| RawError::Request(format!("create: {e}")))?;
        up.put_part(PutPayload::from(Bytes::from(vec![1u8; 1024])))
            .await
            .map_err(|e| RawError::Request(format!("part: {e}")))?;
        match up.complete().await {
            Ok(_) => Ok(200),
            Err(e) => {
                up.abort()
                    .await
                    .map_err(|e| RawError::Request(format!("abort: {e}")))?;
                Ok(status_of(&e))
            }
        }
    }
}

#[async_trait]
impl RawProbe for FakeRaw {
    async fn server_time_ms(&self) -> Result<i64, RawError> {
        i64::try_from(self.server.now().0).map_err(|_| RawError::DateRange)
    }

    async fn conditional_complete(&self, key: &str) -> Result<CondComplete, RawError> {
        let absent_status = self.one(key).await?;
        let existing_status = self.one(key).await?;
        Ok(CondComplete {
            absent_status,
            existing_status,
            requests: 6,
        })
    }

    async fn open_uploads(&self, prefix: &str) -> Result<Vec<PendingUpload>, RawError> {
        Ok(self
            .bucket
            .open_uploads()
            .into_iter()
            .filter(|u| u.key.starts_with(prefix))
            .map(|u| PendingUpload {
                key: u.key,
                id: u.id.to_string(),
            })
            .collect())
    }

    async fn abort_upload(&self, _key: &str, _id: &str) -> Result<(), RawError> {
        Err(RawError::Request(
            "the fake cannot abort an upload it does not hold".into(),
        ))
    }
}

struct Run {
    report: Report,
    bucket: Arc<Bucket>,
}

/// `skew_ms`: the bucket's clock minus the local clock.
async fn doctor(preset: Preset, skew_ms: i64, opts: Options) -> Run {
    let bucket = Bucket::builder().preset(preset).seed(11).build();
    let store = bucket.handle("doctor");
    let local = Arc::new(ManualClock::new(TimeMs(T0)));
    let server = Arc::new(ManualClock::new(TimeMs(
        T0.checked_add_signed(skew_ms).expect("a valid clock"),
    )));
    let raw = FakeRaw {
        store: store.clone(),
        bucket: bucket.clone(),
        server,
    };
    let target = Target::new(store, "pfx", Some(Arc::new(raw)), local, "fault store");
    let report = run(&target, &opts).await;
    bucket.settle().await;
    eprintln!("{}", report.table());
    Run { report, bucket }
}

const ALL: [Preset; 6] = [
    Preset::MinioLike,
    Preset::AwsLike,
    Preset::OvhLike,
    Preset::NoConditional,
    Preset::VersionedNonAtomic,
    Preset::B2Like,
];

fn check<'a>(r: &'a Report, name: &str) -> &'a lunix_s3::doctor::Check {
    r.checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no check named {name:?} in {:#?}", r.checks))
}

fn assert_no_failures(r: &Report) {
    let bad: Vec<_> = r
        .checks
        .iter()
        .filter(|c| matches!(c.status, Status::Fail | Status::Warn))
        .collect();
    assert!(bad.is_empty(), "unexpected failures or warnings: {bad:#?}");
}

#[tokio::test(start_paused = true)]
async fn aws_like_passes_with_409s() {
    let Run { report, .. } = doctor(Preset::AwsLike, 0, Options::default()).await;
    assert_no_failures(&report);
    assert_eq!(report.verdict, Verdict::Authority);
    assert_eq!(report.exit_code, 0);
    let c = check(&report, "409 ConditionalRequestConflict");
    assert_eq!(c.status, Status::Info);
    assert!(c.detail.contains("observed"), "409s were provoked: {c:?}");
    assert!(!c.detail.contains("not observed"), "{c:?}");
    // The races ran: one winner every round on both kinds.
    let swap = check(&report, "8-way concurrent If-Match swap");
    assert!(swap.detail.starts_with("8/8 rounds"), "{swap:?}");
    let create = check(&report, "8-way concurrent create");
    assert!(create.detail.starts_with("5/5 rounds"), "{create:?}");
}

#[tokio::test(start_paused = true)]
async fn ovh_and_minio_like_pass_too() {
    let Run { report, .. } = doctor(Preset::OvhLike, 0, Options::default()).await;
    assert_no_failures(&report);
    assert_eq!(report.exit_code, 0);
    let Run { report, .. } = doctor(Preset::MinioLike, 0, Options::default()).await;
    assert_no_failures(&report);
    assert_eq!(report.exit_code, 0);
    let c = check(&report, "409 ConditionalRequestConflict");
    assert!(
        c.detail.contains("not observed"),
        "MinIO never sends a 409: {c:?}"
    );
    assert!(!report.sizes.is_empty() && report.parallel.is_some());
}

#[tokio::test(start_paused = true)]
async fn no_conditional_fails_naming_the_probe() {
    let Run { report, .. } = doctor(Preset::NoConditional, 0, Options::default()).await;
    assert_eq!(report.verdict, Verdict::NotCapable);
    assert_eq!(report.exit_code, 2);
    let c = check(&report, "create-if-absent (If-None-Match)");
    assert_eq!(c.status, Status::Fail, "{c:?}");
    let p = check(&report, "cas: create over an existing key");
    assert_eq!(p.status, Status::Fail, "{p:?}");
    assert!(p.detail.contains("ignored"), "{p:?}");
}

#[tokio::test(start_paused = true)]
async fn versioned_non_atomic_fails() {
    let Run { report, .. } = doctor(Preset::VersionedNonAtomic, 0, Options::default()).await;
    assert_eq!(report.verdict, Verdict::NotCapable, "{:#?}", report.checks);
    assert_eq!(report.exit_code, 2);
    let c = check(&report, "cas: concurrent swaps from one etag");
    assert_eq!(c.status, Status::Fail, "{c:?}");
    assert!(
        !c.detail.starts_with("1 won"),
        "two winners must show: {c:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn b2_like_is_mirror_only_not_authority() {
    let Run { report, .. } = doctor(Preset::B2Like, 0, Options::default()).await;
    assert_eq!(report.verdict, Verdict::MirrorOnly, "{:#?}", report.checks);
    assert_eq!(report.exit_code, 2);
    let c = check(&report, "create-if-absent (If-None-Match)");
    assert_eq!(c.status, Status::Fail);
    assert!(c.detail.contains("501"), "{c:?}");
    // The rest of the bucket still works as a mirror: plain writes and reads passed.
    assert_eq!(check(&report, "write object (PUT)").status, Status::Pass);
    assert_eq!(check(&report, "read-your-write (GET)").status, Status::Pass);
    // The conditional complete answers 501 too: reported, not required.
    let cc = check(&report, "conditional CompleteMultipartUpload");
    assert_eq!(cc.status, Status::Info);
    assert!(cc.detail.contains("not supported"), "{cc:?}");
}

#[tokio::test(start_paused = true)]
async fn conditional_complete_is_reported_not_required() {
    let Run { report, .. } = doctor(Preset::MinioLike, 0, Options::default()).await;
    let cc = check(&report, "conditional CompleteMultipartUpload");
    assert_eq!(cc.status, Status::Info);
    assert!(cc.detail.starts_with("supported"), "{cc:?}");
}

#[tokio::test(start_paused = true)]
async fn skewed_clock_warns_then_fails() {
    // Under the warning threshold: clean.
    let Run { report, .. } = doctor(Preset::MinioLike, 4_000, Options::default()).await;
    assert_eq!(report.exit_code, 0, "{:#?}", report.checks);
    assert_eq!(report.skew.as_ref().map(|s| s.median_ms), Some(4_000));
    // Above 5 s: a warning, still capable (exit 1).
    let Run { report, .. } = doctor(Preset::MinioLike, 6_000, Options::default()).await;
    assert_eq!(report.verdict, Verdict::AuthorityWithWarnings);
    assert_eq!(report.exit_code, 1);
    assert_eq!(check(&report, "clock skew").status, Status::Warn);
    // Above the 10 s allowance, ahead or behind: not capable.
    for skew in [11_000, -11_000] {
        let Run { report, .. } = doctor(Preset::MinioLike, skew, Options::default()).await;
        assert_eq!(report.verdict, Verdict::NotCapable, "skew {skew}");
        assert_eq!(report.exit_code, 2);
        let c = check(&report, "clock skew");
        assert_eq!(c.status, Status::Fail, "{c:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn cleans_up_its_prefix_and_multiparts() {
    for preset in ALL {
        let bucket = Bucket::builder().preset(preset).seed(3).build();
        // Someone else's objects next to the run's directory survive it.
        let other = Path::from("pfx/other/keep");
        bucket
            .inner()
            .put(&other, PutPayload::from(Bytes::from_static(b"mine")))
            .await
            .expect("seed");
        let store = bucket.handle("doctor");
        let local = Arc::new(ManualClock::new(TimeMs(T0)));
        let raw = FakeRaw {
            store: store.clone(),
            bucket: bucket.clone(),
            server: local.clone(),
        };
        let target = Target::new(store, "pfx", Some(Arc::new(raw)), local, "fault store");
        let report = run(&target, &Options::default()).await;
        bucket.settle().await;
        let left: Vec<String> = bucket
            .inner()
            .list(None)
            .map_ok(|m| m.location.to_string())
            .try_collect()
            .await
            .expect("list");
        assert_eq!(
            left,
            vec!["pfx/other/keep".to_string()],
            "{preset:?}: {report:#?}"
        );
        assert!(
            bucket.open_uploads().is_empty(),
            "{preset:?}: open uploads {:?}",
            bucket.open_uploads()
        );
        assert!(
            report.checks.iter().all(|c| !c.name.starts_with("cleanup")),
            "{preset:?}: cleanup had to complain: {:#?}",
            report.checks
        );
    }
}

#[tokio::test(start_paused = true)]
async fn request_budget_respected() {
    for preset in ALL {
        let Run { report, bucket } = doctor(preset, 0, Options::default()).await;
        let c = bucket.counters();
        assert!(c.total() <= 400, "{preset:?}: {} requests", c.total());
        assert!(
            c.bytes_up + c.bytes_down <= 64 * MIB,
            "{preset:?}: {} bytes",
            c.bytes_up + c.bytes_down
        );
        assert!(
            report.requests <= 400 && report.bytes <= 64 * MIB,
            "{preset:?}"
        );
        // The meter never counts fewer requests than the bucket saw.
        assert!(
            report.requests >= c.total(),
            "{preset:?}: meter {} bucket {}",
            report.requests,
            c.total()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_spent_budget_ends_in_cannot_run_and_still_cleans_up() {
    let opts = Options {
        thorough: false,
        budget: Some(Budget {
            requests: 60,
            bytes: 64 * MIB,
        }),
    };
    let Run { report, bucket } = doctor(Preset::MinioLike, 0, opts).await;
    assert_eq!(report.verdict, Verdict::CannotRun, "{:#?}", report.checks);
    assert_eq!(report.exit_code, 2);
    assert!(
        bucket.counters().total() <= 60,
        "{}",
        bucket.counters().total()
    );
    let left: Vec<_> = bucket
        .inner()
        .list(None)
        .try_collect::<Vec<_>>()
        .await
        .expect("list");
    assert!(left.is_empty(), "{left:?}");
    assert!(bucket.open_uploads().is_empty());
}

#[tokio::test(start_paused = true)]
async fn without_a_signed_client_skew_is_a_warning_not_a_pass() {
    let bucket = Bucket::new();
    let store = bucket.handle("doctor");
    let local = Arc::new(ManualClock::new(TimeMs(T0)));
    let target = Target::new(store, "", None, local, "fault store");
    let report = run(&target, &Options::default()).await;
    assert_eq!(
        report.verdict,
        Verdict::AuthorityWithWarnings,
        "{:#?}",
        report.checks
    );
    assert_eq!(check(&report, "clock skew").status, Status::Warn);
    assert_eq!(
        check(&report, "conditional CompleteMultipartUpload").status,
        Status::Skipped
    );
    let left: Vec<_> = bucket
        .inner()
        .list(None)
        .try_collect::<Vec<_>>()
        .await
        .expect("list");
    assert!(left.is_empty(), "{left:?}");
}
