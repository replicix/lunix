//! A DELETE is never resent once its fence has expired, on the real client
//! (the fault store has no retry layer of its own, so only a real S3 client
//! can show a hidden resend).

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use lunix_iface::clock::ManualClock;
use lunix_iface::gc::DeleteFence;
use lunix_s3::{AsyncBackend, BackendConfig, BackendSpec, DeleteOutcome, S3Credentials};
use lunix_s3fault::scripted_http::{scripted_s3_replies, Reply};

async fn backend_over(endpoint: String, clock: Arc<ManualClock>) -> AsyncBackend {
    let spec = BackendSpec {
        bucket: "bkt-fence".into(),
        prefix: "p".into(),
        region: Some("us-east-1".into()),
        endpoint: Some(endpoint),
        path_style: true,
        allow_http: true,
    };
    let creds = S3Credentials {
        access_key_id: "AKTESTFENCE".into(),
        secret_access_key: "SKTESTFENCE".into(),
        session_token: None,
    };
    let cfg = BackendConfig {
        clock,
        ..BackendConfig::default()
    };
    AsyncBackend::open(
        "fence",
        &spec,
        Some(creds),
        tokio::runtime::Handle::current(),
        cfg,
    )
    .await
    .expect("open")
    .for_volume(&volume())
}

/// The server answers every request 503. The fence runs out right after the
/// first answer: no second request may reach the server, not even one that
/// `object_store` would resend by itself after its own backoff.
#[tokio::test]
async fn no_delete_is_resent_after_the_fence_expired() {
    let (endpoint, seen) = scripted_s3_replies(vec![Reply::status(503)]).await;
    let clock = Arc::new(ManualClock::new(lunix_format::TimeMs(0)));
    let be = backend_over(endpoint, clock.clone()).await;
    let key = be.volume_key(&segment_rel(1)).expect("key");
    let fence = DeleteFence {
        epoch: lunix_format::ids::Epoch(1),
        valid_until: Duration::from_secs(2),
    };
    let watcher = {
        let (seen, clock) = (seen.clone(), clock.clone());
        tokio::spawn(async move {
            while seen.lock().expect("seen").is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            clock.advance(Duration::from_secs(10));
        })
    };
    let out = tokio::time::timeout(Duration::from_secs(20), be.delete(&key, &fence))
        .await
        .expect("the delete returned")
        .expect("outcome");
    watcher.await.expect("watcher");
    assert_eq!(out, DeleteOutcome::Ambiguous);
    // Let any hidden resend (object_store's backoff starts at 100 ms) show up.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let n = seen.lock().expect("seen").len();
    assert_eq!(
        n,
        1,
        "requests that reached the server: {:?}",
        seen.lock().expect("seen")
    );
}
