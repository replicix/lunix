//! A DELETE reaches the bucket at most once per fence-checked attempt and never
//! after the fence, on the real S3 client (the fault store has no retry layer,
//! so only a real client can show a hidden resend, a redirect or a reconnect).
//!
//! Every cell is deterministic: the server counts requests and moves the fence
//! clock itself when it answers; "no resend" is read at the moment the call
//! returns (a hidden resend would happen inside the attempt the call awaits,
//! so the call cannot return before it); the held cells wait on a fence a few
//! hundred milliseconds away and assert only generous bounds.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use lunix_iface::clock::{Clock, ManualClock, SystemClock};
use lunix_iface::gc::DeleteFence;
use lunix_s3::{AsyncBackend, BackendConfig, BackendSpec, DeleteOutcome, S3Credentials};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone)]
enum Action {
    Status(u16),
    /// Read the request, close the connection without an answer.
    Close,
    /// Read the request, never answer.
    Hold,
    /// Wait, then answer 307 to `Location`.
    RedirectAfter(Duration, String),
}

struct Server {
    addr: SocketAddr,
    seen: Arc<AtomicUsize>,
    /// Signalled after the server has written a redirect.
    answered: Arc<tokio::sync::Notify>,
}

impl Server {
    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }
}

/// Reads one request (headers and the body its Content-Length names).
async fn read_request(sock: &mut TcpStream) -> bool {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let Ok(k) = sock.read(&mut chunk).await else {
            return false;
        };
        if k == 0 {
            return false;
        }
        buf.extend_from_slice(&chunk[..k]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let Ok(k) = sock.read(&mut chunk).await else {
            return false;
        };
        if k == 0 {
            return false;
        }
        buf.extend_from_slice(&chunk[..k]);
    }
    true
}

/// A server that counts requests, runs `hook` when one has been read (before
/// the answer) and then does `action`.
async fn serve(action: Action, hook: impl Fn() + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let seen = Arc::new(AtomicUsize::new(0));
    let answered = Arc::new(tokio::sync::Notify::new());
    let (count, hook, done) = (seen.clone(), Arc::new(hook), answered.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let (count, hook, action, done) =
                (count.clone(), hook.clone(), action.clone(), done.clone());
            tokio::spawn(async move {
                if !read_request(&mut sock).await {
                    return;
                }
                count.fetch_add(1, Ordering::SeqCst);
                hook();
                match action {
                    Action::Status(s) => {
                        let body = "<Error><Code>SlowDown</Code></Error>";
                        let answer = format!(
                            "HTTP/1.1 {s} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(answer.as_bytes()).await;
                        let _ = sock.shutdown().await;
                    }
                    Action::Close => drop(sock),
                    Action::Hold => {
                        // Keep the socket open until the client goes away.
                        let mut b = [0u8; 1];
                        let _ = sock.read(&mut b).await;
                    }
                    Action::RedirectAfter(wait, to) => {
                        tokio::time::sleep(wait).await;
                        let answer = format!(
                            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(answer.as_bytes()).await;
                        let _ = sock.shutdown().await;
                        done.notify_one();
                    }
                }
            });
        }
    });
    Server {
        addr,
        seen,
        answered,
    }
}

async fn backend_over(endpoint: String, cfg: BackendConfig) -> AsyncBackend {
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

fn fence(valid_until: Duration) -> DeleteFence {
    DeleteFence {
        epoch: lunix_format::ids::Epoch(1),
        valid_until,
    }
}

/// The fence runs out as the server answers 503: nothing may be resent, not by
/// `object_store` (which resends any 5xx) and not by the call.
#[tokio::test]
async fn no_delete_is_resent_after_the_fence_expired() {
    let clock = Arc::new(ManualClock::new(lunix_format::TimeMs(0)));
    let c2 = clock.clone();
    let srv = serve(Action::Status(503), move || {
        c2.advance(Duration::from_secs(60));
    })
    .await;
    let cfg = BackendConfig {
        clock: clock.clone(),
        ..BackendConfig::default()
    };
    let be = backend_over(srv.endpoint(), cfg).await;
    let key = be.volume_key(&segment_rel(1)).expect("key");
    let out = be
        .delete(&key, &fence(Duration::from_secs(20)))
        .await
        .expect("outcome");
    assert_eq!(out, DeleteOutcome::Ambiguous);
    assert_eq!(srv.seen.load(Ordering::SeqCst), 1);
}

/// A reply that is a closed socket is one request, not two: neither hyper nor
/// the call sends it again.
#[tokio::test]
async fn a_closed_socket_is_not_resent() {
    let srv = serve(Action::Close, || {}).await;
    let be = backend_over(srv.endpoint(), BackendConfig::default()).await;
    let key = be.volume_key(&segment_rel(2)).expect("key");
    let out = be
        .delete(
            &key,
            &fence(SystemClock.monotonic() + Duration::from_secs(3600)),
        )
        .await
        .expect("outcome");
    assert_eq!(out, DeleteOutcome::Ambiguous);
    assert_eq!(srv.seen.load(Ordering::SeqCst), 1);
}

fn short_cfg() -> BackendConfig {
    BackendConfig {
        delete_timeout: Duration::from_secs(2),
        delete_margin: Duration::from_secs(2),
        ..BackendConfig::default()
    }
}

/// A reply that never comes: the attempt is dropped at `valid_until - margin`,
/// 400 ms away, long before the attempt's own limit (2 s).
#[tokio::test]
async fn a_held_reply_is_dropped_at_the_fence() {
    let srv = serve(Action::Hold, || {}).await;
    let cfg = short_cfg();
    let margin = cfg.delete_margin;
    let be = backend_over(srv.endpoint(), cfg).await;
    let key = be.volume_key(&segment_rel(3)).expect("key");
    let until = SystemClock.monotonic() + margin + Duration::from_millis(400);
    let t0 = std::time::Instant::now();
    let out = be.delete(&key, &fence(until)).await.expect("outcome");
    let took = t0.elapsed();
    assert_eq!(out, DeleteOutcome::Ambiguous);
    assert!(
        took >= Duration::from_millis(300) && took < Duration::from_millis(1800),
        "returned at the fence, not at the attempt limit: {took:?}"
    );
    assert_eq!(srv.seen.load(Ordering::SeqCst), 1);
}

/// A 307 that comes after the fence is never followed: the second listener sees
/// nothing. (`object_store`'s options cannot turn redirect following off; the
/// fence drop bounds it.)
#[tokio::test]
async fn a_redirect_after_the_fence_is_not_followed() {
    let second = serve(Action::Status(200), || {}).await;
    let first = serve(
        Action::RedirectAfter(Duration::from_millis(1200), second.endpoint()),
        || {},
    )
    .await;
    let cfg = short_cfg();
    let margin = cfg.delete_margin;
    let be = backend_over(first.endpoint(), cfg).await;
    let key = be.volume_key(&segment_rel(4)).expect("key");
    let until = SystemClock.monotonic() + margin + Duration::from_millis(400);
    let out = be.delete(&key, &fence(until)).await.expect("outcome");
    assert_eq!(out, DeleteOutcome::Ambiguous);
    assert_eq!(first.seen.load(Ordering::SeqCst), 1);
    // The first server answers its 307 at 1.2 s, to a client that has gone;
    // wait for that answer to be written (no wall sleep), then look.
    tokio::time::timeout(Duration::from_secs(10), first.answered.notified())
        .await
        .expect("the server answered");
    assert_eq!(
        second.seen.load(Ordering::SeqCst),
        0,
        "nothing was written after the fence"
    );
}
