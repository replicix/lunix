//! `RawS3`'s failures are typed: callers match the variant, never the text.
//! A one-shot local HTTP server answers the one request each test sends.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;

use lunix_format::TimeMs;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_s3::doctor::{RawError, RawProbe, RawS3};
use lunix_s3::{BackendSpec, S3Credentials};

fn serve_once(reply: &'static str) -> (u16, thread::JoinHandle<()>) {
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
    });
    (port, h)
}

fn raw(port: u16) -> RawS3 {
    let spec = BackendSpec {
        bucket: "b".into(),
        prefix: "p".into(),
        region: Some("us-east-1".into()),
        endpoint: Some(format!("http://127.0.0.1:{port}")),
        path_style: true,
        allow_http: true,
    };
    let creds = S3Credentials {
        access_key_id: "AKIDTEST".into(),
        secret_access_key: "secret".into(),
        session_token: None,
    };
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(TimeMs(1_700_000_000_000)));
    RawS3::new(&spec, creds, clock).expect("a signed client")
}

#[tokio::test]
async fn a_reply_without_a_date_is_no_date() {
    for reply in [
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 200 OK\r\nDate: not a date\r\nContent-Length: 0\r\n\r\n",
    ] {
        let (port, h) = serve_once(reply);
        let e = raw(port)
            .server_time_ms()
            .await
            .expect_err("no usable Date");
        assert_eq!(e, RawError::NoDate);
        h.join().expect("server thread");
    }
}

#[tokio::test]
async fn a_refused_listing_carries_its_status() {
    let (port, h) = serve_once("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
    let e = raw(port).open_uploads("p/").await.expect_err("a 403");
    assert_eq!(
        e,
        RawError::Status {
            step: "listing open uploads",
            status: 403
        }
    );
    h.join().expect("server thread");
}

#[tokio::test]
async fn a_refused_abort_carries_its_status() {
    let (port, h) = serve_once("HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
    let e = raw(port)
        .abort_upload("p/k", "id")
        .await
        .expect_err("a 500");
    assert_eq!(
        e,
        RawError::Status {
            step: "abort",
            status: 500
        }
    );
    h.join().expect("server thread");
}

#[tokio::test]
async fn a_truncated_listing_is_its_own_variant() {
    let (port, h) =
        serve_once("HTTP/1.1 200 OK\r\nContent-Length: 31\r\n\r\n<IsTruncated>true</IsTruncated>");
    let e = raw(port)
        .open_uploads("p/")
        .await
        .expect_err("a second page");
    assert_eq!(e, RawError::TooManyUploads);
    h.join().expect("server thread");
}

#[tokio::test]
async fn an_unreachable_bucket_is_a_request_error() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        l.local_addr().expect("addr").port()
    };
    let e = raw(port)
        .server_time_ms()
        .await
        .expect_err("nothing listens");
    assert!(matches!(e, RawError::Request(_)), "{e:?}");
}
