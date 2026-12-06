// SPDX-License-Identifier: MPL-2.0
//! A scripted HTTP server that answers `object_store`'s real S3 client, for
//! reproducing a backend's observed replies (OVH's 409 before 412; a bucket
//! that is not there) without the backend. Copied from replicix-core
//! `objcas::scripted_http` and made public; extended with a reply delay and a
//! hang-up (a torn response), used to check that [`crate::FaultyStore`]'s
//! injected errors have the shape of the real client's.

use object_store::ObjectStore;
use std::sync::Arc;
use std::time::Duration;

/// One scripted reply: a status and its body.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub body: String,
    /// Wait this long before answering.
    pub delay: Duration,
    /// Close the connection without answering.
    pub hang_up: bool,
}

impl Reply {
    /// The body S3 sends with `status` when a test does not care.
    pub fn status(status: u16) -> Self {
        let body = match status {
            409 => "<Error><Code>OperationAborted</Code><Message>A conflicting \
                    conditional operation is currently in progress against this \
                    resource.</Message></Error>"
                .to_string(),
            412 => "<Error><Code>PreconditionFailed</Code></Error>".to_string(),
            _ => String::new(),
        };
        Self::with_body(status, body)
    }

    pub fn with_body(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
            delay: Duration::ZERO,
            hang_up: false,
        }
    }

    /// A reply that closes the connection without an answer.
    pub fn hang_up() -> Self {
        Self {
            hang_up: true,
            ..Self::with_body(200, "")
        }
    }

    pub fn delayed(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

/// What the server saw of one request.
pub type Seen = Arc<std::sync::Mutex<Vec<String>>>;

/// [`scripted_s3_replies`] with S3's usual bodies for `statuses`.
pub async fn scripted_s3(statuses: Vec<u16>) -> (String, Seen) {
    scripted_s3_replies(statuses.into_iter().map(Reply::status).collect()).await
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        304 => "Not Modified",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        412 => "Precondition Failed",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// A one-shot HTTP responder: answers the n-th request with `replies[n]`
/// (the last one repeats), recording each request's method and path
/// (`"GET /b/meta.json"`; [`methods`] keeps just the methods). Enough of
/// HTTP/1.1 for `object_store`'s S3 client. An empty `replies` answers 500.
pub async fn scripted_s3_replies(replies: Vec<Reply>) -> (String, Seen) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let replies = if replies.is_empty() {
        vec![Reply::status(500)]
    } else {
        replies
    };
    // A test helper: a loopback port that cannot be bound is a broken environment.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener
        .local_addr()
        .expect("a bound listener has an address");
    let seen: Seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        let mut n = 0usize;
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let Some(reply) = replies.get(n.min(replies.len() - 1)).cloned() else {
                return;
            };
            n = n.saturating_add(1);
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Headers, then the body its Content-Length names.
                let head_end = loop {
                    let Ok(k) = sock.read(&mut chunk).await else {
                        return;
                    };
                    if k == 0 {
                        return;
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
                        return;
                    };
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                }
                let request_line = head.lines().next().unwrap_or("");
                let mut parts = request_line.split(' ');
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                if let Ok(mut seen) = log.lock() {
                    seen.push(format!("{method} {target}"));
                }
                if !reply.delay.is_zero() {
                    tokio::time::sleep(reply.delay).await;
                }
                if reply.hang_up {
                    return;
                }
                // A HEAD answer carries no body.
                let body = if method == "HEAD" { "" } else { &reply.body };
                let answer = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nETag: \"e1\"\r\n\
                     Connection: close\r\n\r\n{body}",
                    reply.status,
                    reason(reply.status),
                    body.len()
                );
                // The client may already have gone; there is nobody to tell.
                let _ = sock.write_all(answer.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://{addr}"), seen)
}

/// The methods of the requests `seen` recorded, in order.
pub fn methods(seen: &Seen) -> Vec<String> {
    seen.lock()
        .map(|seen| {
            seen.iter()
                .map(|r| r.split(' ').next().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// `object_store`'s real S3 client against `endpoint`, bucket `b`, no
/// retries, conditional PUT by ETag.
pub fn real_s3(endpoint: &str) -> Result<Arc<dyn ObjectStore>, object_store::Error> {
    Ok(Arc::new(
        object_store::aws::AmazonS3Builder::new()
            .with_endpoint(endpoint)
            .with_allow_http(true)
            .with_bucket_name("b")
            .with_region("us-east-1")
            .with_access_key_id("k")
            .with_secret_access_key("s")
            .with_conditional_put(object_store::aws::S3ConditionalPut::ETagMatch)
            .with_retry(object_store::RetryConfig {
                max_retries: 0,
                retry_timeout: Duration::from_secs(5),
                backoff: Default::default(),
            })
            .build()?,
    ))
}
