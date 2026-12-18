//! `lunix doctor` exit codes, through the real binary (M17 run D). 0 and 1 need
//! a bucket that answers every probe: the verdict-to-code table is pinned in
//! `lunix-s3/tests/doctor_presets.rs`, and this file pins what the command
//! line adds, the cases that end in 2 without a verdict: an address that does
//! not parse, half a credential pair, and an endpoint nobody answers. Each runs
//! the binary in a child with a clean environment, so the process-wide
//! variables of the other tests cannot reach it.

use std::io::Read;
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A child's end: exit code, stdout, stderr.
struct Ended {
    code: Option<i32>,
    out: String,
    err: String,
}

/// Runs `lunix doctor <args>` with only `env` set (besides the path), bounded.
fn doctor(args: &[&str], env: &[(&str, &str)]) -> Ended {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lunix"));
    cmd.arg("doctor")
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn the lunix binary");
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().expect("poll the child") {
            break s;
        }
        if t0.elapsed() > Duration::from_secs(120) {
            child.kill().expect("kill the child that did not end");
            child.wait().expect("reap the killed child");
            panic!("lunix doctor {args:?} did not end within 120 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut out = String::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .read_to_string(&mut out)
        .expect("read stdout");
    let mut err = String::new();
    child
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut err)
        .expect("read stderr");
    Ended {
        code: status.code(),
        out,
        err,
    }
}

/// An address on this host that nothing listens on.
fn closed_endpoint() -> String {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind a port");
    let port = l.local_addr().expect("the port").port();
    drop(l);
    format!("http://127.0.0.1:{port}")
}

#[test]
fn an_address_that_does_not_parse_exits_2_with_no_report() {
    for json in [false, true] {
        let args: &[&str] = if json {
            &["--json", "http://bucket/x"]
        } else {
            &["http://bucket/x"]
        };
        let r = doctor(args, &[]);
        assert_eq!(r.code, Some(2), "json {json}: {}", r.err);
        assert!(r.out.is_empty(), "no report for an address that is refused");
        assert!(r.err.contains("must start with s3://"), "{}", r.err);
    }
}

#[test]
fn half_a_credential_pair_exits_2_and_names_the_rule_not_the_value() {
    let r = doctor(
        &[
            "--id",
            "half",
            "s3://bucket-name/p?region=r&endpoint=http://127.0.0.1:9&allow_http=1",
        ],
        &[("LUNIX_S3_HALF_ACCESS_KEY_ID", "AKHALFPAIR")],
    );
    assert_eq!(r.code, Some(2), "{}", r.err);
    assert!(r.out.is_empty(), "no report without credentials");
    assert!(r.err.contains("must be set together"), "{}", r.err);
    assert!(!r.err.contains("AKHALFPAIR"), "the key id is not echoed");
}

#[test]
fn an_endpoint_nobody_answers_exits_2_and_never_reports_capable() {
    let ep = closed_endpoint();
    let url = format!("s3://bucket-name/p?region=us-east-1&endpoint={ep}&allow_http=1");
    let env = [
        ("LUNIX_S3_DOCTOR_ACCESS_KEY_ID", "AKTEST"),
        ("LUNIX_S3_DOCTOR_SECRET_ACCESS_KEY", "SKTEST"),
    ];
    for json in [false, true] {
        let args: Vec<&str> = if json {
            vec!["--json", &url]
        } else {
            vec![&url]
        };
        let r = doctor(&args, &env);
        assert_eq!(r.code, Some(2), "json {json}: out {} err {}", r.out, r.err);
        let shown = format!("{}{}", r.out, r.err);
        assert!(
            !shown.contains("authority-capable") && !shown.contains("\"authority\""),
            "an unreachable bucket is no authority: {shown}"
        );
        assert!(!shown.contains("SKTEST"), "the secret is not echoed");
    }
}
