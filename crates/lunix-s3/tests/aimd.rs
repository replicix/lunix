//! The PUT window finds the knee of a bandwidth-limited link (plan M3 gate).

mod common;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_s3::{AsyncBackend, BackendConfig, Lane};
use tokio::time::Instant;

const BW: f64 = 64.0 * 1024.0 * 1024.0;
const LAT: Duration = Duration::from_millis(100);
const BODY: usize = 1 << 20;

/// A link of 64 MiB/s shared by every upload, plus 100 ms of latency each.
fn link() -> Tweak {
    let bucket = lunix_s3fault::Bucket::new();
    let mut tw = Tweak::new(bucket.inner());
    let free_at = Arc::new(Mutex::new(Instant::now()));
    tw.before_put = Some(Box::new(move |len| {
        let free_at = free_at.clone();
        Box::pin(async move {
            tokio::time::sleep(LAT).await;
            #[allow(clippy::cast_precision_loss)] // test sizes
            let tx = Duration::from_secs_f64(len as f64 / BW);
            let end = {
                let mut g = free_at.lock().expect("link lock");
                let start = (*g).max(Instant::now());
                *g = start + tx;
                *g
            };
            tokio::time::sleep_until(end).await;
        })
    }));
    tw
}

async fn run(share: f64, secs: u64, body_len: usize) -> (Vec<usize>, Vec<u64>) {
    let cfg = BackendConfig {
        upload_share: share,
        ..BackendConfig::default()
    };
    let be = AsyncBackend::from_store(
        "aimd",
        PREFIX,
        Arc::new(link()),
        tokio::runtime::Handle::current(),
        cfg,
    )
    .expect("backend")
    .for_volume(&volume());
    let stop = Arc::new(AtomicBool::new(false));
    let counter = Arc::new(AtomicU64::new(1));
    let body = Bytes::from(vec![3u8; body_len]);
    let mut workers = Vec::new();
    for _ in 0..64 {
        let (be, stop, counter, body) = (be.clone(), stop.clone(), counter.clone(), body.clone());
        workers.push(tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let n = counter.fetch_add(1, Ordering::Relaxed);
                let key = be.volume_key(&segment_rel(n)).expect("key");
                be.put_create(&key, body.clone(), Lane::Bulk)
                    .await
                    .expect("put");
            }
        }));
    }
    let mut samples = Vec::new();
    let mut sent = Vec::new();
    for _ in 0..secs {
        tokio::time::sleep(Duration::from_secs(1)).await;
        samples.push(be.stats().put_window());
        sent.push(be.stats().bytes_up());
    }
    stop.store(true, Ordering::Relaxed);
    for w in workers {
        w.await.expect("worker");
    }
    println!(
        "aimd share={share}: windows per second {samples:?}; {}",
        be.stats().summary()
    );
    (samples, sent)
}

/// Window at which `BODY`-byte uploads fill the link: the latency-bandwidth
/// product in uploads, plus the one being transmitted.
fn knee() -> f64 {
    #[allow(clippy::cast_precision_loss)] // test sizes
    let tx = BODY as f64 / BW;
    LAT.as_secs_f64() / tx + 1.0
}

#[tokio::test(start_paused = true)]
async fn window_finds_knee() {
    let (samples, _) = run(1.0, 120, BODY).await;
    let last = *samples.last().expect("samples");
    let k = knee();
    #[allow(clippy::cast_precision_loss)]
    let w = last as f64;
    assert!(
        w >= k * 0.75 && w <= k * 1.25,
        "window {last} outside 75-125% of the knee {k:.1}"
    );
    let tail = &samples[samples.len() - 60..];
    let mut worst = 0usize;
    for pair in tail.windows(2) {
        worst = worst.max(pair[0].abs_diff(pair[1]));
    }
    assert!(
        worst <= 2,
        "window moved by {worst} steps in the last 60 s: {tail:?}"
    );
}

/// With the default share (0.8) the window stays near the knee (app-limited
/// completions do not grow it) and the limiter holds the upload rate to 0.8 of
/// the link.
#[tokio::test(start_paused = true)]
async fn window_with_share_limiter_stays_near_knee_and_rate_holds() {
    let (samples, sent) = run(0.8, 120, BODY).await;
    let k = knee();
    let tail = &samples[samples.len() - 60..];
    let worst = *tail.iter().max().expect("samples");
    #[allow(clippy::cast_precision_loss)]
    let worst_f = worst as f64;
    assert!(
        worst_f <= k * 1.25,
        "window reached {worst} over the last 60 s (limit {:.1}): {tail:?}",
        k * 1.25
    );
    let bytes = sent[sent.len() - 1] - sent[sent.len() - 61];
    #[allow(clippy::cast_precision_loss)]
    let rate = bytes as f64 / 60.0;
    let want = 0.8 * BW;
    println!(
        "limiter rate {:.1} MiB/s, 0.8 x link {:.1} MiB/s",
        rate / 1048576.0,
        want / 1048576.0
    );
    assert!(
        (rate - want).abs() <= 0.1 * want,
        "rate {:.1} MiB/s, wanted {:.1} +- 10%",
        rate / 1048576.0,
        want / 1048576.0
    );
}

/// The default config uploads segment-sized bodies: 16 MiB under a 32 MiB cap,
/// so two uploads are in flight while the window target stays at 4. The limiter
/// must still hold the rate to 0.8 of the link.
#[tokio::test(start_paused = true)]
async fn limiter_holds_the_rate_at_segment_size_under_the_default_cap() {
    let (_, sent) = run(0.8, 120, 16 << 20).await;
    let bytes = sent[sent.len() - 1] - sent[sent.len() - 61];
    #[allow(clippy::cast_precision_loss)]
    let rate = bytes as f64 / 60.0;
    let want = 0.8 * BW;
    println!(
        "segments: limiter rate {:.1} MiB/s, 0.8 x link {:.1} MiB/s",
        rate / 1048576.0,
        want / 1048576.0
    );
    assert!(
        (rate - want).abs() <= 0.1 * want,
        "rate {:.1} MiB/s, wanted {:.1} +- 10%",
        rate / 1048576.0,
        want / 1048576.0
    );
}
