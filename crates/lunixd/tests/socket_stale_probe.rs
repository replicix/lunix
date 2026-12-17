//! M17 B: the stale-socket probe never waits.
//!
//! A control socket whose listener nobody accepts on (its backlog full) made
//! the old blocking `connect` of the start's probe wait for an accept that
//! never comes, so the start hung with the lock held. The probe is one
//! non-blocking `connect`: a full backlog is a daemon that holds the socket
//! (the start is refused, at once), a refused connect is a stale file (swept),
//! a free socket answers as before.
//!
//! ```text
//! cargo test --release -p lunixd --test socket_stale_probe
//! ```

use std::io;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use rustix::net::{connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

/// `bind` on its own thread, so a probe that blocks shows as a timeout and not
/// as a hung test run.
fn bind_within(path: &Path, wait: Duration) -> Option<io::Result<lunixd::server::Bound>> {
    let (tx, rx) = mpsc::channel();
    let p = path.to_owned();
    // A hung `bind` thread is left behind: the process ends with the test.
    std::thread::spawn(move || {
        let _ = tx.send(lunixd::server::bind(&p, None));
    });
    rx.recv_timeout(wait).ok()
}

/// Fills the backlog of the listener at `path` with non-blocking connects
/// until one would block; the connections stay open (returned).
fn fill_backlog(path: &Path) -> Vec<rustix::fd::OwnedFd> {
    let addr = SocketAddrUnix::new(path).expect("an address");
    let mut held = Vec::new();
    for _ in 0..100_000 {
        let s = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )
        .expect("a socket");
        match connect(&s, &addr) {
            Ok(()) => held.push(s),
            Err(e) if io::Error::from(e).kind() == io::ErrorKind::WouldBlock => return held,
            Err(e) => panic!("connect while filling: {e}"),
        }
    }
    panic!("the backlog never filled");
}

#[test]
fn a_socket_nobody_accepts_on_does_not_stall_the_start() {
    let dir = tempfile::tempdir().expect("a dir");
    let path = dir.path().join("ctl.sock");
    let listener = UnixListener::bind(&path).expect("a listener that never accepts");
    let held = fill_backlog(&path);
    assert!(
        !held.is_empty(),
        "state exists: the backlog took connections"
    );
    let got = bind_within(&path, Duration::from_secs(20))
        .expect("the start's probe blocked on a socket nobody accepts on");
    let e = got.expect_err("a daemon holds the socket: the start is refused");
    assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
    // The holder's socket file was not swept.
    assert!(path.exists());
    drop((listener, held));
}

#[test]
fn a_stale_socket_file_is_swept_and_the_start_goes_through() {
    let dir = tempfile::tempdir().expect("a dir");
    let path = dir.path().join("ctl.sock");
    // A socket file nobody listens on: bind, then drop the listener (the file
    // stays).
    drop(UnixListener::bind(&path).expect("a listener"));
    assert!(path.exists(), "state exists: the stale file");
    let got = bind_within(&path, Duration::from_secs(20)).expect("the probe came back");
    assert!(got.is_ok(), "{:?}", got.err());
}

#[test]
fn a_live_daemon_refuses_the_start() {
    let dir = tempfile::tempdir().expect("a dir");
    let path = dir.path().join("ctl.sock");
    let _live = UnixListener::bind(&path).expect("a listener");
    let got = bind_within(&path, Duration::from_secs(20)).expect("the probe came back");
    let e = got.expect_err("refused");
    assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
}
