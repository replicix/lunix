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
use std::os::unix::fs::PermissionsExt;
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

/// Prepares the socket path: refuses when another daemon answers on it,
/// removes a stale socket file, creates the parent directory.
///
/// # Errors
/// A live daemon on the path, or the file system.
pub fn bind(path: &Path, group: Option<u32>) -> io::Result<std::os::unix::net::UnixListener> {
    if StdStream::connect(path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another daemon answers on the control socket",
        ));
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        use std::os::unix::fs::FileTypeExt;
        if m.file_type().is_socket() {
            std::fs::remove_file(path)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the control socket path exists and is not a socket",
            ));
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // No window in which the socket exists with looser permissions.
    let old = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o177));
    let bound = std::os::unix::net::UnixListener::bind(path);
    rustix::process::umask(old);
    let l = bound?;
    let mode = if group.is_some() { 0o660 } else { 0o600 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    if let Some(gid) = group {
        std::os::unix::fs::chown(path, None, Some(gid))?;
    }
    Ok(l)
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

/// Runs a call on its own thread, bounded by the configured timeout (a long
/// call is not: see below).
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
    let timeout = daemon.config().call_timeout;
    // A long call (`is_long_call`) is not cut off by the call timeout. A gc
    // pass lasts at least its grace plus a rate-limited compaction and ends
    // at once when the volume is detached or quiesced; an attach, a detach,
    // an add and an import carry their own bounds and cancel flags. This
    // thread stops waiting when the client hangs up; the call thread then
    // finishes the call, which is bounded and ends on a quiesce.
    let bounded = !is_long_call(&frame.call);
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
    if bounded {
        return match rx.recv_timeout(timeout) {
            Ok(r) => r,
            Err(_) => (
                Err(CtlError::new(
                    ErrorCode::Internal,
                    format!(
                        "the call did not finish within {} ms; it may still complete",
                        timeout.as_millis()
                    ),
                )),
                After::Continue,
            ),
        };
    }
    loop {
        match rx.recv_timeout(PEER_POLL) {
            Ok(r) => return r,
            Err(mpsc::RecvTimeoutError::Timeout) if !peer_gone(stream) => {}
            Err(_) => {
                return (
                    Err(CtlError::new(
                        ErrorCode::Internal,
                        "the client hung up; the call goes on in the daemon",
                    )),
                    After::Continue,
                )
            }
        }
    }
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
/// exit; returns the exit code. The listener is already bound (nothing is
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

    use super::is_long_call;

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
}
