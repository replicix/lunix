//! `AsyncBackend::server_time_ms` (Fable 54, stop item 1): the clock probe of
//! an open backend signs with the credential provider the backend opened with,
//! static or not, and tells an unreachable bucket from a reply without a
//! usable `Date`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use async_trait::async_trait;
use lunix_s3::{AsyncBackend, BackendConfig, BackendSpec, S3Credentials, ServerTimeError};
use object_store::aws::AwsCredential;
use object_store::CredentialProvider;

const DATE_OK: &str =
    "HTTP/1.1 200 OK\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\nContent-Length: 0\r\n\r\n";
const DATE_MS: i64 = 784_111_777_500;

/// Answers `replies.len()` requests, one connection each, and returns the
/// request heads it saw.
fn serve(replies: Vec<&'static str>) -> (u16, thread::JoinHandle<Vec<String>>) {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let h = thread::spawn(move || {
        let mut heads = Vec::new();
        for reply in replies {
            let (mut c, _) = l.accept().expect("accept");
            let mut seen = Vec::new();
            let mut buf = [0u8; 2048];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = c.read(&mut buf).expect("read");
                assert!(n > 0, "the client closed before the head ended");
                seen.extend_from_slice(&buf[..n]);
            }
            c.write_all(reply.as_bytes()).expect("write");
            heads.push(String::from_utf8_lossy(&seen).into_owned());
        }
        heads
    });
    (port, h)
}

fn spec(port: u16) -> BackendSpec {
    BackendSpec {
        bucket: "b".into(),
        prefix: "p".into(),
        region: Some("us-east-1".into()),
        endpoint: Some(format!("http://127.0.0.1:{port}")),
        path_style: true,
        allow_http: true,
    }
}

/// A provider that is not a static pair: it hands out a new key id at every
/// call, as a rotating role does.
#[derive(Debug, Default)]
struct Rotating {
    calls: AtomicUsize,
}

#[async_trait]
impl CredentialProvider for Rotating {
    type Credential = AwsCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(AwsCredential {
            key_id: format!("AKIDROTATED{n}"),
            secret_key: "never-on-the-wire".into(),
            token: Some("session-token".into()),
        }))
    }
}

async fn open_static(port: u16) -> AsyncBackend {
    let creds = S3Credentials {
        access_key_id: "AKIDSTATIC".into(),
        secret_access_key: "never-on-the-wire".into(),
        session_token: None,
    };
    AsyncBackend::open(
        "t",
        &spec(port),
        Some(creds),
        tokio::runtime::Handle::current(),
        BackendConfig::default(),
    )
    .await
    .expect("open")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_static_credential_backend_reads_the_bucket_clock() {
    let (port, h) = serve(vec![DATE_OK]);
    let b = open_static(port).await;
    assert_eq!(b.server_time_ms().await, Ok(DATE_MS));
    let heads = h.join().expect("server");
    assert!(heads[0].starts_with("HEAD /b/"), "{}", heads[0]);
    assert!(heads[0].contains("Credential=AKIDSTATIC/"), "{}", heads[0]);
    assert!(!heads[0].contains("never-on-the-wire"));
    // A volume-scoped clone keeps the probe.
    let (port, h) = serve(vec![DATE_OK]);
    let b = open_static(port)
        .await
        .for_volume(&lunix_format::VolumeUuid([1; 16]));
    assert_eq!(b.server_time_ms().await, Ok(DATE_MS));
    h.join().expect("server");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rotating_provider_signs_every_probe_with_its_current_credential() {
    let (port, h) = serve(vec![DATE_OK, DATE_OK]);
    let provider = Arc::new(Rotating::default());
    let b = AsyncBackend::open_with(
        "t",
        &spec(port),
        Some(provider.clone()),
        tokio::runtime::Handle::current(),
        BackendConfig::default(),
    )
    .await
    .expect("open");
    let before = provider.calls.load(Ordering::SeqCst);
    assert_eq!(b.server_time_ms().await, Ok(DATE_MS));
    assert_eq!(b.server_time_ms().await, Ok(DATE_MS));
    let heads = h.join().expect("server");
    // The probe asked the provider itself, twice, and signed with what it got.
    assert_eq!(provider.calls.load(Ordering::SeqCst) - before, 2);
    let key_of = |head: &str| {
        let i = head.find("Credential=AKIDROTATED").expect("a rotated key");
        head[i + "Credential=AKIDROTATED".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
    };
    assert_ne!(key_of(&heads[0]), key_of(&heads[1]), "{heads:?}");
    assert!(heads[0].contains("x-amz-security-token"), "{}", heads[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bucket_that_does_not_answer_is_unreachable() {
    // A port nothing listens on.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        l.local_addr().expect("addr").port()
    };
    let b = open_static(port).await;
    assert_eq!(b.server_time_ms().await, Err(ServerTimeError::Unreachable));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_without_a_date_is_not_unreachable() {
    for reply in [
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 200 OK\r\nDate: not a date\r\nContent-Length: 0\r\n\r\n",
    ] {
        let (port, h) = serve(vec![reply]);
        let b = open_static(port).await;
        assert_eq!(b.server_time_ms().await, Err(ServerTimeError::NoDate));
        h.join().expect("server");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_over_a_given_store_has_no_probe() {
    let b = AsyncBackend::from_store(
        "t",
        "p",
        Arc::new(object_store::memory::InMemory::new()),
        tokio::runtime::Handle::current(),
        BackendConfig::default(),
    )
    .expect("backend");
    assert_eq!(b.server_time_ms().await, Err(ServerTimeError::NoProbe));
}

/// A provider that never answers.
#[derive(Debug)]
struct Stuck;

#[async_trait]
impl CredentialProvider for Stuck {
    type Credential = AwsCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        std::future::pending().await
    }
}

fn short_cap() -> BackendConfig {
    BackendConfig {
        call_cap: std::time::Duration::from_millis(400),
        ..BackendConfig::default()
    }
}

/// Review S4: the probe is one call of at most `call_cap`, whatever stalls: a
/// credential provider that never answers, or a bucket that accepts the
/// connection and says nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probe_ends_within_the_call_cap() {
    let outer = std::time::Duration::from_secs(10);

    // The provider is asked at every probe; open_with does not ask it.
    let b = AsyncBackend::open_with(
        "t",
        &spec(1),
        Some(Arc::new(Stuck)),
        tokio::runtime::Handle::current(),
        short_cap(),
    )
    .await
    .expect("open");
    let r = tokio::time::timeout(outer, b.server_time_ms())
        .await
        .expect("a provider that never answers held the probe past the cap");
    assert_eq!(r, Err(ServerTimeError::Unreachable));

    // A bucket that accepts and never replies.
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let creds = S3Credentials {
        access_key_id: "AKIDSTATIC".into(),
        secret_access_key: "never-on-the-wire".into(),
        session_token: None,
    };
    let b = AsyncBackend::open(
        "t",
        &spec(port),
        Some(creds),
        tokio::runtime::Handle::current(),
        short_cap(),
    )
    .await
    .expect("open");
    let r = tokio::time::timeout(outer, b.server_time_ms())
        .await
        .expect("a silent bucket held the probe past the cap");
    assert_eq!(r, Err(ServerTimeError::Unreachable));
    drop(l);
}
