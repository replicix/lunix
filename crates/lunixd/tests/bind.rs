//! Kfix MUST 1 and SHOULD 1-3, and kfix2 MUST 1 (the start lock file), for `server::bind`: it never replaces what is at
//! the path, sweeps its fixed staging name, takes paths up to 107 bytes and
//! leaves nothing behind. No O_DIRECT here: the sockets live in the temp dir.

use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};

/// The process's supplementary groups (a chown to one of them would succeed).
fn supplementary_groups() -> Vec<u32> {
    rustix::process::getgroups()
        .expect("getgroups")
        .into_iter()
        .map(|g| g.as_raw())
        .collect()
}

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
    assert_eq!(e.kind(), ErrorKind::WouldBlock, "the lock stops it first");
    assert_eq!(std::fs::metadata(&sock).expect("stat").ino(), ino);
    let _client = UnixStream::connect(&sock).expect("the first daemon still answers");
    first.accept().expect("the first listener accepts it");
    assert_eq!(
        entries(t.path()),
        [".ctl.sock.lock", "ctl.sock"],
        "the failed bind left nothing"
    );
}

/// The probe is the second check: a daemon that took no lock (an old binary)
/// and listens on the path is still found.
#[test]
fn a_live_listener_without_the_lock_is_found_by_the_probe() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let live = UnixListener::bind(&sock).expect("a listener that took no lock");
    let ino = std::fs::metadata(&sock).expect("stat").ino();
    let e = lunixd::server::bind(&sock, None).expect_err("bind beside a live listener");
    assert_eq!(e.kind(), ErrorKind::AddrInUse);
    assert_eq!(std::fs::metadata(&sock).expect("stat").ino(), ino);
    drop(live);
}

#[test]
fn a_regular_file_at_the_path_is_an_error_and_stays_intact() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    std::fs::write(&sock, b"precious").expect("write the file");
    let e = lunixd::server::bind(&sock, None).expect_err("bind over a file");
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&sock).expect("read"), b"precious");
    assert_eq!(entries(t.path()), [".ctl.sock.lock", "ctl.sock"]);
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
    assert_eq!(entries(t.path()), [".ctl.sock.lock", "ctl.sock"]);
}

/// Kfix2 MUST 1: a lock on the directory (any reader can take one) does not
/// block a start.
#[test]
fn a_flock_on_the_directory_does_not_block_the_bind() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let dir = std::fs::File::open(t.path()).expect("open the directory");
    rustix::fs::flock(&dir, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("take the directory lock");
    let l = lunixd::server::bind(&sock, None).expect("bind beside a directory lock");
    drop(l);
    drop(dir);
}

/// A held lock on the lock file blocks the start; the file is 0600 and stays.
#[test]
fn a_held_start_lock_fails_the_bind_and_the_lock_file_is_private() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let lock_path = t.path().join(".ctl.sock.lock");
    let first = lunixd::server::bind(&sock, None).expect("first bind");
    assert_eq!(
        std::fs::metadata(&lock_path)
            .expect("the lock file exists")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let (listener, lock) = first.into_parts();
    drop(listener);
    drop(lock);
    // Another process holds the lock file.
    let other = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open the lock file");
    rustix::fs::flock(&other, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .expect("take the lock");
    let e = lunixd::server::bind(&sock, None).expect_err("bind under a held lock");
    assert_eq!(e.kind(), ErrorKind::WouldBlock);
    assert!(
        e.to_string()
            .contains("another lunixd is starting or running"),
        "{e}"
    );
    drop(other);
    drop(lunixd::server::bind(&sock, None).expect("bind once the lock is free"));
    assert!(lock_path.exists(), "the lock file is never unlinked");
}

/// A lock file left by an earlier run with a looser mode is made private; the
/// bind does not accept it as it is. (A foreign-owned one is refused, which
/// needs a second user: not tested here.)
#[test]
fn a_lock_file_with_a_loose_mode_is_made_private() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let lock_path = t.path().join(".ctl.sock.lock");
    std::fs::write(&lock_path, b"").expect("an old lock file");
    std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o666))
        .expect("loosen the mode");
    let b = lunixd::server::bind(&sock, None).expect("bind over the old lock file");
    assert_eq!(
        std::fs::metadata(&lock_path)
            .expect("the lock file exists")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    drop(b);
}

/// Two sockets in one directory do not block each other.
#[test]
fn two_names_in_one_directory_both_bind() {
    let t = tempfile::tempdir().expect("scratch");
    let a = lunixd::server::bind(&t.path().join("a.sock"), None).expect("bind a");
    let b = lunixd::server::bind(&t.path().join("b.sock"), None).expect("bind b");
    let _ca = UnixStream::connect(t.path().join("a.sock")).expect("a answers");
    let _cb = UnixStream::connect(t.path().join("b.sock")).expect("b answers");
    drop((a, b));
}

/// A draining daemon: its listener is closed (a connect is refused) but it
/// still holds the lock, so a restart does not remove its socket and run
/// beside it.
#[test]
fn a_closed_listener_with_its_lock_still_held_keeps_a_second_start_out() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let first = lunixd::server::bind(&sock, None).expect("first bind");
    let (listener, lock) = first.into_parts();
    drop(listener);
    let e = UnixStream::connect(&sock).expect_err("nobody listens any more");
    assert_eq!(e.kind(), ErrorKind::ConnectionRefused);
    let ino = std::fs::symlink_metadata(&sock).expect("stat").ino();
    let e = lunixd::server::bind(&sock, None).expect_err("second bind");
    assert_eq!(e.kind(), ErrorKind::WouldBlock);
    assert_eq!(
        std::fs::symlink_metadata(&sock).expect("stat").ino(),
        ino,
        "the draining daemon's socket was not removed"
    );
    drop(lock);
    drop(lunixd::server::bind(&sock, None).expect("bind once the first daemon is gone"));
}

/// A name that is not UTF-8 gets its own lock and staging names.
#[test]
fn non_utf8_names_do_not_share_a_lock() {
    use std::os::unix::ffi::OsStrExt;
    let t = tempfile::tempdir().expect("scratch");
    let a = t.path().join(std::ffi::OsStr::from_bytes(b"s\xff1"));
    let b = t.path().join(std::ffi::OsStr::from_bytes(b"s\xfe1"));
    let la = lunixd::server::bind(&a, None).expect("bind a");
    let lb = lunixd::server::bind(&b, None).expect("bind b");
    drop((la, lb));
}

/// A dangling symlink and a datagram socket at the path are errors and stay.
#[test]
fn a_dangling_symlink_or_a_datagram_socket_is_refused_and_left_alone() {
    let t = tempfile::tempdir().expect("scratch");
    let link = t.path().join("link.sock");
    std::os::unix::fs::symlink(t.path().join("nowhere"), &link).expect("symlink");
    let e = lunixd::server::bind(&link, None).expect_err("bind over a symlink");
    assert_eq!(e.kind(), ErrorKind::AlreadyExists);
    assert_eq!(
        std::fs::read_link(&link).expect("still a link"),
        t.path().join("nowhere")
    );

    let dg = t.path().join("dgram.sock");
    let _d = std::os::unix::net::UnixDatagram::bind(&dg).expect("datagram socket");
    let ino = std::fs::symlink_metadata(&dg).expect("stat").ino();
    lunixd::server::bind(&dg, None).expect_err("bind over a datagram socket");
    assert_eq!(std::fs::symlink_metadata(&dg).expect("stat").ino(), ino);
}

#[test]
fn a_foreign_leftover_staging_directory_is_swept() {
    let t = tempfile::tempdir().expect("scratch");
    let sock = t.path().join("ctl.sock");
    let left = t.path().join(".ctl.sock.bind");
    std::fs::create_dir(&left).expect("leftover directory");
    let _held = UnixListener::bind(left.join("ctl.sock")).expect("a socket in the leftover");
    let l = lunixd::server::bind(&sock, None).expect("bind");
    assert_eq!(
        entries(t.path()),
        [".ctl.sock.lock", "ctl.sock"],
        "only the socket remains"
    );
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
    let groups = supplementary_groups();
    let foreign = (1..)
        .find(|g| *g != gid && !groups.contains(g))
        .expect("another gid");
    let e = lunixd::server::bind(&sock, Some(foreign)).expect_err("chown to a foreign group");
    assert_eq!(e.kind(), ErrorKind::PermissionDenied);
    assert!(
        entries(t.path()) == [".ctl.sock.lock"],
        "nothing left behind: {:?}",
        entries(t.path())
    );
}
