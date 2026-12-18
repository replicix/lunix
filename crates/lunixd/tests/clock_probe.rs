//! Fable 54 stop item 1: the attach's clock probe goes through the volume's own
//! lease client, whatever its credential source. Over `ConfigBackends` and a
//! local HTTP server that answers the signed HEAD with a canned `Date`: static
//! keys (the environment), and a non-static source (the AWS chain, here the
//! chain's environment link). An unreachable bucket stays `Probe`, a reply
//! without a usable `Date` is `ClockUnreadable`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;

use lunix_iface::clock::{Clock, SystemClock};
use lunix_iface::ctl::ErrorCode;
use lunixd::bucket::runtime::BucketRuntime;
use lunixd::bucket::{BackendFactory, BackendKind, ConfigBackends, FactoryError};
use lunixd::config::DaemonConfig;

const URL: &str = "s3://bucket-name/p";
const DATE_OK: &str =
    "HTTP/1.1 200 OK\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\nContent-Length: 0\r\n\r\n";
const DATE_MS: i64 = 784_111_777_500;

fn serve_once(reply: &'static str) -> (u16, thread::JoinHandle<String>) {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let h = thread::spawn(move || {
        let (mut c, _) = l.accept().expect("accept");
        let mut seen = Vec::new();
        let mut buf = [0u8; 2048];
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

fn factory(port: u16, env: Vec<(String, String)>) -> ConfigBackends {
    let cfg = DaemonConfig::parse(&format!(
        "backend.main.endpoint = \"http://127.0.0.1:{port}\"\n\
         backend.main.allow_http = true\nbackend.main.path_style = true\n\
         backend.main.region = \"us-east-1\"\nbackend.main.chain = true\n"
    ))
    .expect("config");
    let rt = Arc::new(BucketRuntime::new(1));
    ConfigBackends::with_sources(
        &cfg,
        rt,
        Box::new(move |name| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())),
        Box::new(|| None),
    )
}

fn clock() -> Arc<dyn Clock> {
    Arc::new(SystemClock)
}

fn static_env(key: &str) -> Vec<(String, String)> {
    vec![
        ("LUNIX_S3_MAIN_ACCESS_KEY_ID".into(), key.into()),
        (
            "LUNIX_S3_MAIN_SECRET_ACCESS_KEY".into(),
            "never-on-the-wire".into(),
        ),
    ]
}

/// One test: the chain case sets process environment, which no other test of
/// this binary may race with.
#[test]
fn the_probe_reads_the_bucket_clock_through_the_volumes_own_client() {
    // Static keys.
    let (port, h) = serve_once(DATE_OK);
    let f = factory(port, static_env("AKIDSTATIC"));
    let lease = f
        .open("main", URL, BackendKind::Lease, clock())
        .expect("the lease client");
    assert_eq!(
        f.server_time_ms("main", &lease, clock()).expect("probe"),
        DATE_MS
    );
    let head = h.join().expect("server");
    assert!(head.contains("Credential=AKIDSTATIC/"), "{head}");
    assert!(!head.contains("never-on-the-wire"), "{head}");

    // Not static: nothing in the daemon's own sources, so the AWS chain
    // decides, here through its environment link.
    std::env::set_var("AWS_ACCESS_KEY_ID", "AKIDCHAIN");
    std::env::set_var("AWS_SECRET_ACCESS_KEY", "never-on-the-wire");
    std::env::set_var("AWS_EC2_METADATA_DISABLED", "true");
    std::env::set_var("AWS_CONFIG_FILE", "/nonexistent/lunix-config");
    std::env::set_var(
        "AWS_SHARED_CREDENTIALS_FILE",
        "/nonexistent/lunix-credentials",
    );
    let (port, h) = serve_once(DATE_OK);
    let f = factory(port, vec![]);
    let lease = f
        .open("main", URL, BackendKind::Lease, clock())
        .expect("the lease client over the chain");
    assert_eq!(
        f.server_time_ms("main", &lease, clock()).expect("probe"),
        DATE_MS
    );
    let head = h.join().expect("server");
    assert!(head.contains("Credential=AKIDCHAIN/"), "{head}");

    // A reply without a usable Date refuses (the skew code); nothing listening
    // is `Probe` (the attach retries it inside --wait and then fails typed).
    let (port, h) = serve_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
    let f = factory(port, static_env("AKIDSTATIC"));
    let lease = f
        .open("main", URL, BackendKind::Lease, clock())
        .expect("the lease client");
    let e = f
        .server_time_ms("main", &lease, clock())
        .expect_err("no Date");
    assert!(matches!(e, FactoryError::ClockUnreadable { .. }), "{e:?}");
    assert_eq!(e.ctl().code, ErrorCode::ClockSkew);
    h.join().expect("server");

    let port = {
        let l = TcpListener::bind("127.0.0.1:0").expect("bind");
        l.local_addr().expect("addr").port()
    };
    let f = factory(port, static_env("AKIDSTATIC"));
    let lease = f
        .open("main", URL, BackendKind::Lease, clock())
        .expect("the lease client");
    let e = f
        .server_time_ms("main", &lease, clock())
        .expect_err("unreachable");
    assert!(matches!(e, FactoryError::Probe { .. }), "{e:?}");
    assert_eq!(e.ctl().code, ErrorCode::BucketUnreachable);
}
