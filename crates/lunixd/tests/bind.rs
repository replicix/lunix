//! Kfix MUST 1 and SHOULD 1-3 for `server::bind`: it never replaces what is at
//! the path, sweeps its fixed staging name, takes paths up to 107 bytes and
//! leaves nothing behind. No O_DIRECT here: the sockets live in the temp dir.

use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};

fn entries(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .expect("list the directory")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn a_second_bind_fails_while_the_first_is_alive() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let first = lunixd::server::bind(&sock, None).expect("first bind");
    let ino = std::fs::metadata(&sock).expect("stat").ino();
    let e = lunixd::server::bind(&sock, None).expect_err("second bind");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    assert_eq!(std::fs::metadata(&sock).expect("stat").ino(), ino);
    let _client = UnixStream::connect(&sock).expect("the first daemon still answers");
    first.accept().expect("the first listener accepts it");
    assert_eq!(
        entries(t.path()),
        ["ctl.sock"],
        "the failed bind left nothing"
    );
}

#[test]
fn a_regular_file_at_the_path_is_an_error_and_stays_intact() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    std::fs::write(&sock, b"precious").expect("write the file");
    let e = lunixd::server::bind(&sock, None).expect_err("bind over a file");
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&sock).expect("read"), b"precious");
    assert_eq!(entries(t.path()), ["ctl.sock"]);
}

/// The stale-socket policy: a socket file nobody listens on is replaced.
#[test]
fn a_stale_socket_is_replaced_and_the_new_listener_answers() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    drop(lunixd::server::bind(&sock, None).expect("first bind"));
    assert!(
        std::fs::symlink_metadata(&sock)
            .expect("stale file")
            .file_type()
            .is_socket(),
        "the dead daemon's socket file is still there"
    );
    let old = std::fs::metadata(&sock).expect("stat").ino();
    let l = lunixd::server::bind(&sock, None).expect("bind over the stale socket");
    assert_ne!(std::fs::metadata(&sock).expect("stat").ino(), old);
    let _c = UnixStream::connect(&sock).expect("the new listener answers");
    l.accept().expect("accepts");
    assert_eq!(entries(t.path()), ["ctl.sock"]);
}

#[test]
fn a_concurrent_start_holding_the_directory_lock_fails_the_bind() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let dir = std::fs::File::open(t.path()).expect("open the directory");
    rustix::fs::flock(&dir, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("take the lock");
    let e = lunixd::server::bind(&sock, None).expect_err("bind under a held lock");
    assert_eq!(e.kind(), ErrorKind::WouldBlock);
    assert!(!sock.exists());
    drop(dir);
    drop(lunixd::server::bind(&sock, None).expect("bind once the lock is free"));
}

#[test]
fn a_foreign_leftover_staging_directory_is_swept() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let left = t.path().join(".ctl.sock.bind");
    std::fs::create_dir(&left).expect("leftover directory");
    let _held = UnixListener::bind(left.join("ctl.sock")).expect("a socket in the leftover");
    let l = lunixd::server::bind(&sock, None).expect("bind");
    assert_eq!(entries(t.path()), ["ctl.sock"], "only the socket remains");
    drop(l);
}

#[test]
fn a_path_of_104_bytes_binds_and_one_of_108_is_refused() {
    let t = tempfile::tempdir().expect("scratch");
    let base = t.path().as_os_str().len();
    assert!(
        base < 100,
        "the scratch directory is too deep for this test: {base}"
    );
    let name = "a".repeat(104 - base - 1);
    let sock = t.path().join(&name);
    assert_eq!(sock.as_os_str().len(), 104);
    let l = lunixd::server::bind(&sock, None).expect("bind a 104 byte path");
    let _c = UnixStream::connect(&sock).expect("a client connects at that path");
    drop(l);

    let long = t.path().join("b".repeat(108 - base - 1));
    assert_eq!(long.as_os_str().len(), 108);
    let e = lunixd::server::bind(&long, None).expect_err("a 108 byte path");
    assert_eq!(e.kind(), ErrorKind::InvalidInput);
}

#[test]
fn the_group_socket_is_0660_with_the_group_and_a_failed_chown_leaves_nothing() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let gid = rustix::process::getgid().as_raw();
    let l = lunixd::server::bind(&sock, Some(gid)).expect("bind with the own group");
    let m = std::fs::metadata(&sock).expect("stat");
    assert_eq!(m.permissions().mode() & 0o777, 0o660);
    assert_eq!(m.gid(), gid);
    drop(l);
    std::fs::remove_file(&sock).expect("remove");

    if rustix::process::getuid().is_root() {
        return; // root can chown to any group: no failing chown to test
    }
    let foreign = (1..).find(|g| *g != gid).expect("another gid");
    let e = lunixd::server::bind(&sock, Some(foreign)).expect_err("chown to a foreign group");
    assert_eq!(e.kind(), ErrorKind::PermissionDenied);
    assert!(
        entries(t.path()).is_empty(),
        "nothing left behind: {:?}",
        entries(t.path())
    );
}
