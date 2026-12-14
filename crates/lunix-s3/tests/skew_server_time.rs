//! `lunix_s3::server_time_ms` over the real signed client, against a one-shot
//! local HTTP server that answers a HEAD with a canned `Date` header.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;

use lunix_format::TimeMs;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_s3::{server_time_ms, BackendSpec, S3Credentials};

/// Serves one request with `reply` (the head and blank line) and returns the
/// request head it saw.
fn serve_once(reply: &'static str) -> (u16, thread::JoinHandle<String>) {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let h = thread::spawn(move || {
        let (mut c, _) = l.accept().expect("accept");
        let mut seen = Vec::new();
        let mut buf = [0u8; 1024];
        while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = c.read(&mut buf).expect("read");
            assert!(n > 0, "the client closed before the head ended");
            seen.extend_from_slice(&buf[..n]);
        }
        c.write_all(reply.as_bytes()).expect("write");
        String::from_utf8_lossy(&seen).into_owned()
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

fn creds() -> S3Credentials {
    S3Credentials {
        access_key_id: "AKIDTEST".into(),
        secret_access_key: "secret".into(),
        session_token: None,
    }
}

fn clock() -> Arc<dyn Clock> {
    Arc::new(ManualClock::new(TimeMs(1_700_000_000_000)))
}

#[tokio::test]
async fn reads_the_date_header_as_the_middle_of_its_second() {
    let (port, h) = serve_once(
        "HTTP/1.1 200 OK\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\nContent-Length: 0\r\n\r\n",
    );
    let ms = server_time_ms(&spec(port), creds(), clock())
        .await
        .expect("server time");
    assert_eq!(ms, 784_111_777_500);
    let head = h.join().expect("server thread");
    assert!(head.starts_with("HEAD /b/"), "{head}");
    assert!(
        !head.contains("secret"),
        "the secret never goes on the wire"
    );
}

#[tokio::test]
async fn a_reply_without_a_date_is_an_error() {
    let (port, h) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    let e = server_time_ms(&spec(port), creds(), clock())
        .await
        .expect_err("no Date header");
    assert!(e.to_string().contains("Date"), "{e}");
    h.join().expect("server thread");
}
