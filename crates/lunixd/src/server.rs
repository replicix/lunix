//! The control server (plan M12a step 3) and the signals (step 7).
//!
//! The tokio runtime exists only here: it accepts connections and waits for
//! signals. Each connection is one blocking task that reads frames with the
//! `lunix-iface` framing (`read_frame` keeps the payload in zeroizing memory:
//! it may carry a passphrase), checks the version and `Request::validate`,
//! and runs the call on a separate thread bounded by the per-call timeout. A
//! call that outlives its timeout gets an error reply and keeps running; the
//! volume's mutex makes the next call on that volume wait for it.
//!
//! `SIGTERM`, `SIGINT` and `SIGUSR2` quiesce every device and exit without a
//! stop command (W1); when a quiesce fails the daemon keeps serving and logs.

use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdStream;
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use lunix_iface::ctl::{
    from_payload, read_frame, to_payload, write_frame, CtlError, ErrorCode, FrameError,
    RequestFrame, Response, ResponseFrame, MAX_FRAME, PROTOCOL_VERSION,
};
use tokio::net::UnixListener;
use tokio::signal::unix::{signal, SignalKind};

use crate::audit::Peer;
use crate::daemon::{After, Daemon};

/// A bound control socket and the start lock that guards it. The lock is a
/// `flock` on a file next to the socket; it lives as long as this value, so a
/// daemon that has closed its listener but not yet exited still keeps a
/// restart out.
#[derive(Debug)]
pub struct Bound {
    listener: std::os::unix::net::UnixListener,
    lock: std::fs::File,
}

impl Bound {
    /// The listener.
    #[must_use]
    pub fn listener(&self) -> &std::os::unix::net::UnixListener {
        &self.listener
    }

    /// Splits the listener from the lock (the lock must then be kept by the
    /// caller for as long as the daemon runs).
    #[must_use]
    pub fn into_parts(self) -> (std::os::unix::net::UnixListener, std::fs::File) {
        (self.listener, self.lock)
    }
}

impl std::ops::Deref for Bound {
    type Target = std::os::unix::net::UnixListener;
    fn deref(&self) -> &Self::Target {
        &self.listener
    }
}

/// Prepares the socket path and binds it: refuses when another daemon answers
/// on it, removes a stale socket file, creates the parent directory.
///
/// The whole sequence runs under an exclusive `flock` of a lock file
/// `.<name>.lock` next to the socket (mode 0600, never unlinked, opened
/// without following a symlink). The lock is returned with the listener and
/// held for the life of the daemon (the caller keeps the [`Bound`] until it
/// exits), so a draining daemon that no longer listens still keeps a second
/// start out; a concurrent start fails with `WouldBlock` instead of waiting.
/// A directory lock would let any reader of the directory block every start,
/// and two sockets in one directory would block each other; the lock file
/// avoids both. The probe (`connect`) is the second check. A socket file is
/// removed only when a `connect` to it is refused (nobody listens); any other
/// answer, or a path that is not a socket, is an error. The socket is
/// published without replacing anything (`link`), so even a start that
/// ignores the lock cannot take the path from a live daemon. A binary from
/// before the lock file takes no lock: against such a start the probe and
/// the `link` are the only protection (an upgrade must stop the old daemon
/// first).
///
/// The socket is bound at `<staging>/s` when that path fits `sun_path`, and
/// through `/proc/self/fd/<staging dir>/s` otherwise (then `/proc` must be
/// mounted); the permission, group and publish steps use the staging
/// directory's descriptor, never its path. The path of the socket itself must
/// be shorter than 108 bytes. The address `local_addr()` reports is the
/// staging path; nothing reads it.
///
/// # Errors
/// A live daemon or a non-socket on the path, a concurrent start, a path of
/// 108 bytes or more, or the file system.
pub fn bind(path: &Path, group: Option<u32>) -> io::Result<Bound> {
    if path.as_os_str().len() >= SUN_PATH_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the control socket path is 108 bytes or longer",
        ));
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket path has no name"))?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(dir)?;
    // The publish and the mode and group set on the staged socket follow the
    // parent as it is: that is sound only while nobody else can write to it.
    let dm = std::fs::metadata(dir)?;
    if dm.permissions().mode() & 0o022 != 0 {
        tracing::warn!(dir = %dir.display(), "the control socket's directory is writable by group or others");
    }
    if dm.uid() != 0 && dm.uid() != rustix::process::geteuid().as_raw() {
        tracing::warn!(dir = %dir.display(), uid = dm.uid(), "the control socket's directory belongs to neither this user nor root");
    }
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(sibling_name(name, ".", ".lock")))?;
    // `mode` applies only at creation: a lock file that was there before may
    // be shared or foreign, and a file anyone can open for writing lets
    // another user hold the lock and block every start.
    let st = rustix::fs::fstat(&lock)?;
    if st.st_uid != rustix::process::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the start lock file belongs to another user",
        ));
    }
    if st.st_mode & 0o777 != 0o600 {
        rustix::fs::fchmod(&lock, rustix::fs::Mode::from_raw_mode(0o600))?;
    }
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).map_err(
        |e| {
            let e = io::Error::from(e);
            if e.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another lunixd is starting or running on this socket",
                )
            } else {
                e
            }
        },
    )?;
    match probe(path) {
        Ok(()) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another daemon answers on the control socket",
            ))
        }
        // A listener whose backlog is full: somebody holds the socket and does
        // not accept. Never stale, and never waited for.
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another daemon holds the control socket and does not accept (its backlog is full)",
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            // Nobody listens: only now a socket file is stale.
            if let Ok(m) = std::fs::symlink_metadata(path) {
                if m.file_type().is_socket() {
                    std::fs::remove_file(path)?;
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            // Not a socket, no permission, a loop: not ours to decide.
            if std::fs::symlink_metadata(path).is_ok() {
                return Err(e);
            }
        }
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the control socket path exists and is not a socket",
            ));
        }
    }
    // No window in which the socket exists with looser permissions, and no
    // process-wide umask change (a thread creating a directory meanwhile would
    // get one without the search bit): bind inside a private staging directory
    // (0700), set the final mode there, then link the socket into place.
    let staging = dir.join(sibling_name(name, ".", ".bind"));
    // A leftover of a crashed start (it may hold a socket) is ours to remove:
    // the name is fixed and only a holder of the lock touches it.
    match std::fs::remove_dir_all(&staging) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let made = bind_staged(&staging, path, group);
    if let Err(e) = std::fs::remove_dir(&staging) {
        // The socket is published (or the error below is the one to report);
        // a leftover is swept by the next start.
        tracing::warn!(error = %e, dir = %staging.display(), "cannot remove the socket staging directory");
    }
    Ok(Bound {
        listener: made?,
        lock,
    })
}

/// One non-blocking `connect` to the socket at `path`: it answers at once
/// whatever the listener does (a stream `connect` to a listener that never
/// accepts blocks once its backlog is full, and a start must not wait for
/// that). `Ok` means a listener took the connection; `WouldBlock` that one
/// exists and its backlog is full; `ConnectionRefused` that nobody listens.
fn probe(path: &Path) -> io::Result<()> {
    use rustix::net::{
        connect, socket_with, AddressFamily, SocketAddrUnix, SocketFlags, SocketType,
    };
    let addr = SocketAddrUnix::new(path)?;
    let sock = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    connect(&sock, &addr)?;
    Ok(())
}

/// `<prefix><name><suffix>` built from the raw name (a lossy conversion would
/// make two different non-UTF-8 names share a lock and a staging directory).
fn sibling_name(name: &std::ffi::OsStr, prefix: &str, suffix: &str) -> std::ffi::OsString {
    let mut s = std::ffi::OsString::from(prefix);
    s.push(name);
    s.push(suffix);
    s
}

/// The socket's name inside the staging directory.
const STAGED_NAME: &str = "s";

/// `sun_path` holds 108 bytes including the terminating NUL.
const SUN_PATH_MAX: usize = 108;

/// Where to bind the staged socket: `<staging>/s` when that fits `sun_path`,
/// else through the held directory's descriptor under `/proc`.
fn bind_path(staging: &Path, held: std::os::fd::RawFd) -> (std::path::PathBuf, bool) {
    let direct = staging.join(STAGED_NAME);
    if direct.as_os_str().len() < SUN_PATH_MAX {
        (direct, false)
    } else {
        (
            std::path::PathBuf::from(format!("/proc/self/fd/{held}")).join(STAGED_NAME),
            true,
        )
    }
}

fn bind_staged(
    staging: &Path,
    path: &Path,
    group: Option<u32>,
) -> io::Result<std::os::unix::net::UnixListener> {
    let held = std::fs::File::open(staging)?;
    let (at, via_proc) = bind_path(staging, std::os::fd::AsRawFd::as_raw_fd(&held));
    let l = std::os::unix::net::UnixListener::bind(&at).map_err(|e| {
        if via_proc {
            io::Error::new(
                e.kind(),
                format!("cannot bind through /proc/self/fd (is /proc mounted?): {e}"),
            )
        } else {
            e
        }
    })?;
    let mode = if group.is_some() { 0o660 } else { 0o600 };
    // Every step names the socket relative to the held directory, so a
    // staging directory swapped for another one cannot redirect it.
    let done = (|| {
        rustix::fs::chmodat(
            &held,
            STAGED_NAME,
            rustix::fs::Mode::from_raw_mode(mode),
            rustix::fs::AtFlags::empty(),
        )
        .map_err(io::Error::from)?;
        if let Some(gid) = group {
            rustix::fs::chownat(
                &held,
                STAGED_NAME,
                None,
                Some(rustix::process::Gid::from_raw(gid)),
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            )
            .map_err(io::Error::from)?;
        }
        publish(&held, STAGED_NAME, path)
    })();
    if let Err(e) = done {
        // The error is the one to report; the staged socket must not linger.
        if let Err(c) = rustix::fs::unlinkat(&held, STAGED_NAME, rustix::fs::AtFlags::empty()) {
            tracing::warn!(error = %c, "cannot remove the staged control socket");
        }
        return Err(e);
    }
    Ok(l)
}

/// Puts the socket `name` of the directory `held` at `path` and removes the
/// staged name. `link` fails with `AlreadyExists` where `rename` would replace
/// what is there; a failed removal of the staged name after the link is
/// logged, not an error (the socket is published and the staging directory is
/// swept at the next start).
fn publish(held: &std::fs::File, name: &str, path: &Path) -> io::Result<()> {
    rustix::fs::linkat(
        held,
        name,
        rustix::fs::CWD,
        path,
        rustix::fs::AtFlags::empty(),
    )
    .map_err(io::Error::from)?;
    if let Err(e) = rustix::fs::unlinkat(held, name, rustix::fs::AtFlags::empty()) {
        tracing::warn!(error = %e, "cannot remove the staged control socket name");
    }
    Ok(())
}

fn reply(stream: &mut StdStream, frame: &ResponseFrame) -> Result<(), FrameError> {
    let payload = to_payload(frame)?;
    write_frame(stream, &payload, MAX_FRAME)
}

fn peer_of(stream: &tokio::net::UnixStream) -> Peer {
    match stream.peer_cred() {
        Ok(c) => Peer {
            uid: Some(c.uid()),
            gid: Some(c.gid()),
            pid: c.pid(),
        },
        Err(_) => Peer::default(),
    }
}

/// Serves one connection until it closes. Returns the exit code when a call
/// asked the daemon to exit.
fn connection(daemon: &Arc<Daemon>, mut stream: StdStream, peer: Peer) -> Option<i32> {
    loop {
        let payload = match read_frame(&mut stream, MAX_FRAME) {
            Ok(p) => p,
            Err(FrameError::Eof) => return None,
            Err(e) => {
                // Oversized, empty or truncated: say so once and close.
                let _ = reply(
                    &mut stream,
                    &ResponseFrame::err(0, CtlError::new(ErrorCode::Invalid, e.to_string())),
                );
                return None;
            }
        };
        let frame: RequestFrame = match from_payload(&payload) {
            Ok(f) => f,
            Err(_) => {
                let id = serde_json::from_slice::<serde_json::Value>(&payload)
                    .ok()
                    .and_then(|v| v.get("id").and_then(serde_json::Value::as_u64))
                    .unwrap_or(0);
                drop(payload);
                if reply(
                    &mut stream,
                    &ResponseFrame::err(id, CtlError::new(ErrorCode::Invalid, "malformed request")),
                )
                .is_err()
                {
                    return None;
                }
                continue;
            }
        };
        drop(payload);
        let id = frame.id;
        if frame.v != PROTOCOL_VERSION {
            let e = CtlError::new(
                ErrorCode::Invalid,
                format!("protocol version {} is not {PROTOCOL_VERSION}", frame.v),
            );
            if reply(&mut stream, &ResponseFrame::err(id, e)).is_err() {
                return None;
            }
            continue;
        }
        if let Err(e) = frame.call.validate() {
            daemon.audit_refused(peer, &frame.call, &e.to_string());
            if reply(
                &mut stream,
                &ResponseFrame::err(id, CtlError::new(ErrorCode::Invalid, e.to_string())),
            )
            .is_err()
            {
                return None;
            }
            continue;
        }
        let (res, after) = run_call(daemon, peer, frame, &stream);
        let out = match res {
            Ok(r) => ResponseFrame::ok(id, r),
            Err(e) => ResponseFrame::err(id, e),
        };
        let sent = reply(&mut stream, &out);
        if let After::Exit(code) = after {
            return Some(code);
        }
        if sent.is_err() {
            return None;
        }
    }
}

/// True for the calls that leave the `call_timeout_ms` class (design 2.1,
/// S8): each has its own bound (`--wait`, the detach's publish and stop
/// bounds, the add's step bounds, a gc pass's grace) and its progress is
/// answered by `volume_status` (`Attaching`, `Detaching`, `Adding`,
/// `Importing`). The client's own `--timeout` still applies.
pub fn is_long_call(call: &lunix_iface::ctl::Request) -> bool {
    use lunix_iface::ctl::Request;
    match call {
        Request::Attach(_)
        | Request::Detach(_)
        | Request::BackendAdd(_)
        | Request::VolumeImport(_) => true,
        // A complete LIST and a HEAD per absent object behind a desk with no
        // bound of its own: a long call like `gc --remote-scan` (S5).
        Request::GcBucketCompare(_) => true,
        Request::Gc(g) => !g.dry_run,
        Request::Ping
        | Request::VolumeCreate(_)
        | Request::VolumeList
        | Request::VolumeStatus(_)
        | Request::Resize(_)
        | Request::Space(_)
        | Request::QuiesceAll
        | Request::GcStatus(_)
        | Request::BackendList(_)
        | Request::Mode(_) => false,
    }
}

/// How long the reply to a call may take (design 2.1, S8; run J carry).
///
/// An ordinary call: `call_timeout_ms`. A long call that has its own bound:
/// that bound plus `call_timeout_ms` as the margin, so a wait that is set to
/// an hour is not cut off at ten minutes, and a call whose bound is wrong or
/// whose step hangs still gets an answer. `None`: no reply bound, only the
/// client's hang-up ends the wait (a gc pass, which lasts at least its grace
/// and ends on a detach or a quiesce).
///
/// The own bounds: an attach, its `--wait` (or the default one) and the
/// drain of a backlog (`detach_publish_timeout`); a detach, the engine-quiesce
/// watchdog (the larger of the explicit `timeouts.engine_ms` and the detach
/// bound, which the config check keeps in step); a backend add, its hold
/// budget and retry backoffs; an import, none (its length grows with the
/// volume): `None`, only the client's hang-up ends the wait.
pub fn reply_bound(
    call: &lunix_iface::ctl::Request,
    cfg: &crate::config::DaemonConfig,
    default_wait: &dyn Fn(&str) -> Duration,
) -> Option<Duration> {
    use lunix_iface::ctl::Request;
    let margin = cfg.call_timeout;
    let own = match call {
        Request::Gc(g) if !g.dry_run => return None,
        // The compare runs as long as its LIST and HEADs do; the client's
        // hang-up ends the wait (S5).
        Request::GcBucketCompare(_) => return None,
        // The wait for a lease or a bucket, then the drain of a backlog the
        // reconcile may need (`detach_publish_timeout`, the attach's
        // `drain_bound`), then the margin.
        Request::Attach(a) => match (a.wait_ms, a.wait_default) {
            (Some(ms), _) => Duration::from_millis(ms),
            (None, true) => default_wait(&a.name),
            (None, false) => Duration::ZERO,
        }
        .saturating_add(cfg.remote.detach_publish_timeout),
        Request::Detach(_) => {
            let bound = cfg.remote.detach_bound().unwrap_or(Duration::MAX);
            cfg.remote.engine_timeout.map_or(bound, |t| t.max(bound))
        }
        Request::BackendAdd(_) => crate::daemon::add_own_bound(cfg.full_timeout),
        // An import's length grows with the volume and has no bound of its own:
        // only the client's hang-up ends the wait (`run_call` watches it).
        Request::VolumeImport(_) => return None,
        Request::Gc(_)
        | Request::Ping
        | Request::VolumeCreate(_)
        | Request::VolumeList
        | Request::VolumeStatus(_)
        | Request::Resize(_)
        | Request::Space(_)
        | Request::QuiesceAll
        | Request::GcStatus(_)
        | Request::BackendList(_)
        | Request::Mode(_) => return Some(margin),
    };
    Some(own.saturating_add(margin))
}

/// What ended the wait for a call's reply.
#[derive(Debug, PartialEq, Eq)]
enum Waited<T> {
    Reply(T),
    /// The reply bound passed; the call goes on in the daemon.
    TimedOut,
    /// The client hung up; the call goes on in the daemon.
    PeerGone,
    /// The call's thread ended without an answer (a panic).
    Died,
}

/// Waits for the reply of a call: until `bound` (none: for ever), looking at
/// the client every [`PEER_POLL`] for a call that has no ordinary timeout. An
/// ordinary call is not tied to its client's presence (the answer is just
/// lost), as before.
fn wait_reply<T>(
    rx: &mpsc::Receiver<T>,
    bound: Option<Duration>,
    watch_peer: bool,
    peer_gone: &dyn Fn() -> bool,
) -> Waited<T> {
    let end = bound.and_then(|b| std::time::Instant::now().checked_add(b));
    loop {
        let slice = match end {
            Some(end) => {
                let left = end.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return Waited::TimedOut;
                }
                if watch_peer {
                    left.min(PEER_POLL)
                } else {
                    left
                }
            }
            None => PEER_POLL,
        };
        match rx.recv_timeout(slice) {
            Ok(r) => return Waited::Reply(r),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if watch_peer && peer_gone() {
                    return Waited::PeerGone;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Waited::Died,
        }
    }
}

/// Runs a call on its own thread and waits for its reply by [`reply_bound`].
fn run_call(
    daemon: &Arc<Daemon>,
    peer: Peer,
    frame: RequestFrame,
    stream: &StdStream,
) -> (Result<Response, CtlError>, After) {
    // QuiesceAll is bounded by its own watchdogs and must never be cut off
    // from its exit (M12a review M2): it runs inline, without the timeout.
    if matches!(frame.call, lunix_iface::ctl::Request::QuiesceAll) {
        return daemon.handle(peer, frame.call);
    }
    // A long call (`is_long_call`) leaves the ordinary timeout for its own
    // bound plus a margin (`reply_bound`). A call past its bound gets the typed
    // `still_running` error (not `internal`: a script must not read it as a
    // failure, the call may complete) and goes on in the daemon, which is
    // bounded and ends on a quiesce; this thread also stops waiting when the
    // client hangs up.
    let bound = reply_bound(&frame.call, daemon.config(), &|n| {
        daemon.attach_default_wait(n)
    });
    let long = is_long_call(&frame.call);
    let (tx, rx) = mpsc::channel();
    let d = Arc::clone(daemon);
    let spawned = std::thread::Builder::new()
        .name("lunixd-call".into())
        .spawn(move || {
            let _ = tx.send(d.handle(peer, frame.call));
        });
    if spawned.is_err() {
        return (
            Err(CtlError::new(
                ErrorCode::Internal,
                "cannot start a call thread",
            )),
            After::Continue,
        );
    }
    match wait_reply(&rx, bound, long, &|| peer_gone(stream)) {
        Waited::Reply(r) => r,
        Waited::TimedOut => (
            Err(still_running(&format!(
                "the call did not finish within {} ms",
                bound.map_or(0, |b| b.as_millis())
            ))),
            After::Continue,
        ),
        Waited::Died => (
            Err(CtlError::new(
                ErrorCode::Internal,
                "the call ended without an answer",
            )),
            After::Continue,
        ),
        Waited::PeerGone => (Err(still_running("the client hung up")), After::Continue),
    }
}

/// The answer for a call the daemon stopped waiting for. The call is neither
/// cancelled nor failed: a detach may still release its lease, an attach may
/// still come up. `volume_status` shows how far it is.
fn still_running(why: &str) -> CtlError {
    CtlError::new(
        ErrorCode::StillRunning,
        format!("{why}; the call is still running in the daemon and may complete (see volume status); its result is not known here"),
    )
}

/// How often a call without a timeout checks that its client is still there.
const PEER_POLL: Duration = Duration::from_secs(1);

/// True when the client closed its end of the connection.
fn peer_gone(stream: &StdStream) -> bool {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let mut fds = [PollFd::new(stream, PollFlags::RDHUP)];
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    match poll(&mut fds, Some(&zero)) {
        Ok(n) if n > 0 => fds[0]
            .revents()
            .intersects(PollFlags::RDHUP | PollFlags::HUP | PollFlags::ERR),
        _ => false,
    }
}

/// Accepts connections and handles signals until a call or a signal asks to
/// exit; returns the exit code. The socket is already bound (nothing is
/// accepted yet) and the signal handlers are installed before `startup` runs
/// (startup recovery, M12a review m2), so a `SIGTERM` during recovery is a
/// quiesce, never the default action.
///
/// # Errors
/// The listener or the signal setup failed.
pub fn run(
    daemon: Arc<Daemon>,
    listener: std::os::unix::net::UnixListener,
    startup: impl FnOnce(&Arc<Daemon>) + Send + 'static,
) -> io::Result<i32> {
    // By value: the listener closes when this returns, so a client that
    // connects after that is refused, not left waiting. The caller keeps the
    // start lock (from `Bound::into_parts`) until it exits.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(256)
        .thread_name("lunixd-ctl")
        .enable_all()
        .build()?;
    let code = rt.block_on(async move {
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        let (exit_tx, mut exit_rx) = tokio::sync::mpsc::unbounded_channel::<i32>();
        daemon.set_exit_sender(exit_tx.clone());
        for kind in [
            SignalKind::terminate(),
            SignalKind::interrupt(),
            SignalKind::user_defined2(),
        ] {
            let mut sig = signal(kind)?;
            let d = Arc::clone(&daemon);
            tokio::spawn(async move {
                while sig.recv().await.is_some() {
                    tracing::info!("signal: quiescing every device");
                    // Its own thread, not the blocking pool that connections
                    // may fill (M12a review m9); the exit is requested by
                    // quiesce_all itself.
                    let d2 = Arc::clone(&d);
                    let spawned = std::thread::Builder::new()
                        .name("lunixd-quiesce".into())
                        .spawn(move || {
                            if let (Err(e), _) = d2.quiesce_all() {
                                tracing::error!(error = %e.message, "quiesce on signal failed; still running");
                            }
                        });
                    if let Err(e) = spawned {
                        tracing::error!(error = %e, "cannot start the quiesce thread");
                    }
                }
            });
        }
        // The exit channel is read while startup runs: a signal during
        // recovery quiesces and must end the process even if recovery is
        // still blocked (M12a re-review R4).
        let d = Arc::clone(&daemon);
        let startup_task = tokio::task::spawn_blocking(move || startup(&d));
        tokio::select! {
            r = startup_task => r.map_err(io::Error::other)?,
            Some(code) = exit_rx.recv() => return io::Result::Ok(code),
        }
        tracing::info!("control socket ready");
        let idle = daemon.config().conn_idle_timeout;
        loop {
            tokio::select! {
                Some(code) = exit_rx.recv() => return io::Result::Ok(code),
                acc = listener.accept() => {
                    let (stream, _) = match acc {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!(error = %e, "accept failed");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                    };
                    let peer = peer_of(&stream);
                    let std = stream.into_std()?;
                    std.set_nonblocking(false)?;
                    // An idle client is closed, so connections cannot pin
                    // the blocking pool for ever.
                    std.set_read_timeout(Some(idle))?;
                    let d = Arc::clone(&daemon);
                    let tx = exit_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        if let Some(code) = connection(&d, std, peer) {
                            let _ = tx.send(code);
                        }
                    });
                }
            }
        }
    });
    // Connections may be blocked reading an idle client, and after a quiesce
    // the volume mutexes stay locked: do not wait for any of them.
    rt.shutdown_background();
    code
}

#[cfg(test)]
mod tests {
    use lunix_iface::ctl::{
        Attach, BackendAdd, BackendRole, Detach, GcRequest, ModeKind, ModeRequest, NameParam,
        Request, VolumeImport,
    };

    use std::sync::mpsc;
    use std::time::Duration;

    use super::{bind_path, is_long_call, publish, reply_bound, wait_reply, Waited};

    fn name() -> NameParam {
        NameParam { name: "v".into() }
    }

    /// Design 2.1 (S8) and carry 95: the calls with their own bounds and
    /// progress leave the call-timeout class, and only they do.
    #[test]
    fn exactly_the_long_calls_leave_the_call_timeout() {
        let gc = |dry_run| {
            Request::Gc(GcRequest {
                name: "v".into(),
                dry_run,
                remote_scan: false,
            })
        };
        let long = [
            Request::Attach(Attach::default()),
            Request::Detach(Detach::from(name())),
            Request::BackendAdd(BackendAdd {
                name: "v".into(),
                url: "s3://b/p".into(),
                id: "main".into(),
                role: BackendRole::Authority,
                keep_store: false,
                ack_plain: false,
                accept_warnings: false,
            }),
            Request::VolumeImport(VolumeImport {
                name: "v".into(),
                url: "s3://b/p".into(),
                dir: "/d".into(),
                backend: None,
                credential: None,
                force: false,
            }),
            gc(false),
            Request::GcBucketCompare(name()),
        ];
        for r in &long {
            assert!(is_long_call(r), "{r:?} is long");
        }
        let short = [
            Request::Ping,
            Request::VolumeList,
            Request::VolumeStatus(name()),
            Request::GcStatus(name()),
            Request::BackendList(name()),
            Request::Mode(ModeRequest {
                name: "v".into(),
                mode: ModeKind::Async,
                interval_ms: None,
                max_unsynced: None,
            }),
            gc(true),
            Request::QuiesceAll,
        ];
        for r in &short {
            assert!(!is_long_call(r), "{r:?} is bounded");
        }
    }

    fn cfg() -> crate::config::DaemonConfig {
        crate::config::DaemonConfig::default()
    }

    /// Run J carry (design 2.1, S8): every long call has a reply bound made
    /// of its own bound and the call timeout as margin; a gc pass has none.
    #[test]
    fn long_calls_have_a_reply_bound_from_their_own_bound() {
        let c = cfg();
        let margin = c.call_timeout;
        // An attach also waits for the drain of a backlog (`drain_bound`).
        let drain = c.remote.detach_publish_timeout;
        let none = |_: &str| Duration::ZERO;
        let attach = |wait_ms| {
            Request::Attach(Attach {
                wait_ms,
                ..Attach::default()
            })
        };
        assert_eq!(
            reply_bound(&attach(None), &c, &none),
            Some(margin + drain),
            "the drain of a backlog is inside the attach's bound"
        );
        assert_eq!(
            reply_bound(&attach(Some(3_600_000)), &c, &none),
            Some(margin + drain + Duration::from_secs(3600)),
            "an hour of --wait outlives the ordinary timeout"
        );
        // Detach: the 250 s detach bound of the defaults, then more with an
        // explicit engine timeout above it, never less.
        assert_eq!(
            reply_bound(&Request::Detach(Detach::from(name())), &c, &none),
            Some(margin + Duration::from_secs(250))
        );
        let mut big = cfg();
        big.remote.engine_timeout = Some(Duration::from_secs(900));
        assert_eq!(
            reply_bound(&Request::Detach(Detach::from(name())), &big, &none),
            Some(margin + Duration::from_secs(900))
        );
        // The add: half the full timeout plus 1 + 2 + 4 s of backoff.
        let add = Request::BackendAdd(BackendAdd {
            name: "v".into(),
            url: "s3://b/p".into(),
            id: "main".into(),
            role: BackendRole::Authority,
            keep_store: false,
            ack_plain: false,
            accept_warnings: false,
        });
        assert_eq!(
            reply_bound(&add, &c, &none),
            Some(margin + c.full_timeout / 2 + Duration::from_secs(7))
        );
        let import = Request::VolumeImport(VolumeImport {
            name: "v".into(),
            url: "s3://b/p".into(),
            dir: "/d".into(),
            backend: None,
            credential: None,
            force: false,
        });
        assert_eq!(
            reply_bound(&import, &c, &none),
            None,
            "an import has no bound of its own: the peer watch only"
        );
        // `--wait` with no value: the volume's own default wait, asked by name.
        let default = |n: &str| {
            assert_eq!(n, "v", "the volume's name is asked");
            Duration::from_secs(110)
        };
        let waiting_default = Request::Attach(Attach {
            name: "v".into(),
            wait_default: true,
            ..Attach::default()
        });
        assert_eq!(
            reply_bound(&waiting_default, &c, &default),
            Some(margin + drain + Duration::from_secs(110))
        );
        // An explicit `--wait` wins over the default.
        let both = Request::Attach(Attach {
            name: "v".into(),
            wait_ms: Some(5_000),
            wait_default: true,
            ..Attach::default()
        });
        assert_eq!(
            reply_bound(&both, &c, &default),
            Some(margin + drain + Duration::from_secs(5))
        );
        let gc = |dry_run| {
            Request::Gc(GcRequest {
                name: "v".into(),
                dry_run,
                remote_scan: false,
            })
        };
        assert_eq!(reply_bound(&gc(false), &c, &none), None);
        assert_eq!(reply_bound(&gc(true), &c, &none), Some(margin));
        assert_eq!(
            reply_bound(&Request::GcBucketCompare(name()), &c, &none),
            None,
            "the compare is a long call like a gc pass"
        );
        assert_eq!(reply_bound(&Request::Ping, &c, &none), Some(margin));
        // Every call that is long has a bound, bar the gc pass.
        for r in [&attach(None), &add] {
            assert!(is_long_call(r) && reply_bound(r, &c, &none).is_some());
        }
    }

    /// A call the daemon stops waiting for answers `still_running`, never
    /// `internal`: a script must not read it as a failed call (review m16i S8).
    #[test]
    fn a_call_past_its_bound_is_still_running_not_internal() {
        let e = super::still_running("the call did not finish within 5 ms");
        assert_eq!(e.code, lunix_iface::ctl::ErrorCode::StillRunning);
        assert_eq!(e.code.exit_code(), 11);
        assert!(e.message.contains("still running"), "{}", e.message);
    }

    /// A call that never answers ends at its bound, and a long call whose
    /// client left ends at the next look at the client.
    #[test]
    fn the_wait_for_a_reply_ends_at_its_bound() {
        let (tx, rx) = mpsc::channel::<u8>();
        let t0 = std::time::Instant::now();
        assert_eq!(
            wait_reply(&rx, Some(Duration::from_millis(150)), true, &|| false),
            Waited::TimedOut
        );
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(150) && took < Duration::from_secs(20),
            "{took:?}"
        );
        assert_eq!(
            wait_reply(&rx, Some(Duration::from_millis(50)), false, &|| true),
            Waited::TimedOut,
            "an ordinary call does not look at the client"
        );
        tx.send(7).expect("send");
        assert_eq!(
            wait_reply(&rx, Some(Duration::from_secs(60)), true, &|| false),
            Waited::Reply(7)
        );
        // No bound: only the client's leaving ends it.
        assert_eq!(wait_reply(&rx, None, true, &|| true), Waited::PeerGone);
        drop(tx);
        assert_eq!(
            wait_reply(&rx, Some(Duration::from_secs(60)), true, &|| false),
            Waited::Died
        );
    }

    /// Kfix MUST 1: publishing the staged socket never replaces what is at the
    /// path (a second daemon racing the first one's start).
    #[test]
    fn publish_does_not_replace_an_existing_path() {
        let t = tempfile::tempdir().expect("scratch");
        let staged = t.path().join("staged");
        let _staged_listener =
            std::os::unix::net::UnixListener::bind(&staged).expect("bind the staged socket");
        let live = t.path().join("live");
        let _live_listener = std::os::unix::net::UnixListener::bind(&live).expect("bind the live");
        let live_ino =
            std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&live).expect("stat"));
        let held = std::fs::File::open(t.path()).expect("open the directory");
        let e = publish(&held, "staged", &live).expect_err("an occupied path is refused");
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        let now = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&live).expect("stat"));
        assert_eq!(
            now, live_ino,
            "the live socket is still the one at the path"
        );
        std::os::unix::net::UnixStream::connect(&live).expect("the live socket still answers");
        assert!(
            staged.exists(),
            "a refused publish leaves the staged name to its caller"
        );

        let free = t.path().join("free");
        publish(&held, "staged", &free).expect("a free path is taken");
        assert!(free.exists() && !staged.exists());
        std::os::unix::net::UnixStream::connect(&free).expect("the published socket answers");
    }

    /// Kfix SHOULD 1: a staging path that fits `sun_path` is bound directly
    /// (no `/proc` needed); only a longer one goes through the descriptor.
    #[test]
    fn bind_path_uses_proc_only_when_the_staging_path_is_too_long() {
        let short = std::path::Path::new("/run/lunix/.ctl.sock.bind");
        assert_eq!(
            bind_path(short, 7),
            (
                std::path::PathBuf::from("/run/lunix/.ctl.sock.bind/s"),
                false
            )
        );
        // 106 bytes of staging path plus "/s" is 108: too long.
        let long = std::path::PathBuf::from(format!("/{}", "a".repeat(105)));
        assert_eq!(long.as_os_str().len(), 106);
        assert_eq!(
            bind_path(&long, 7),
            (std::path::PathBuf::from("/proc/self/fd/7/s"), true)
        );
        // 105 plus "/s" is 107: still direct.
        let edge = std::path::PathBuf::from(format!("/{}", "a".repeat(104)));
        assert!(!bind_path(&edge, 7).1);
    }
}
