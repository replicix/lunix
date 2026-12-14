//! The control-socket client.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use lunix_iface::ctl::{
    from_payload, read_frame, to_payload, write_frame, FrameError, Outcome, Request, RequestFrame,
    Response, ResponseFrame, MAX_FRAME, PROTOCOL_VERSION,
};

use crate::error::CliError;

/// One connection to `lunixd`.
pub struct Client {
    stream: UnixStream,
    next_id: u64,
    timeout: Duration,
}

/// How long to wait for a reply by default (attach and gc can be slow).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

impl Client {
    /// Connects to the control socket.
    ///
    /// # Errors
    /// [`CliError::Connect`] with the OS error.
    pub fn connect(path: &Path) -> Result<Self, CliError> {
        Self::connect_with_timeout(path, DEFAULT_TIMEOUT)
    }

    /// Connects with a reply timeout. The long calls of [`read_timeout`] are
    /// never subject to it.
    ///
    /// # Errors
    /// [`CliError::Connect`] with the OS error.
    pub fn connect_with_timeout(path: &Path, timeout: Duration) -> Result<Self, CliError> {
        let stream = UnixStream::connect(path).map_err(|source| CliError::Connect {
            path: path.display().to_string(),
            source,
        })?;
        Ok(Self {
            stream,
            next_id: 1,
            timeout,
        })
    }

    /// Sends a request and waits for its response. The request is validated
    /// first, so a bad field is a usage error without a round trip.
    ///
    /// # Errors
    /// `Usage` for an invalid request, `Protocol` for a broken stream or a
    /// reply that does not match, `Daemon` for an error response.
    pub fn call(&mut self, req: Request) -> Result<Response, CliError> {
        req.validate().map_err(|e| CliError::Usage(e.to_string()))?;
        let wait = read_timeout(&req, self.timeout);
        self.stream
            .set_read_timeout(wait)
            .map_err(|e| CliError::Other(format!("control socket: {e}")))?;
        let id = self.next_id;
        self.next_id += 1;
        let payload = to_payload(&RequestFrame::new(id, req)).map_err(frame_err)?;
        write_frame(&mut self.stream, &payload, MAX_FRAME).map_err(frame_err)?;
        let reply = read_frame(&mut self.stream, MAX_FRAME).map_err(frame_err)?;
        let frame: ResponseFrame = from_payload(&reply).map_err(frame_err)?;
        if frame.v != PROTOCOL_VERSION {
            return Err(CliError::Protocol(format!(
                "the daemon speaks protocol {}, this client speaks {PROTOCOL_VERSION}",
                frame.v
            )));
        }
        if frame.id != id {
            return Err(CliError::Protocol(
                "the daemon answered a different request".to_owned(),
            ));
        }
        match frame.result {
            Outcome::Ok(r) => Ok(r),
            Outcome::Err(e) => Err(CliError::Daemon(e)),
        }
    }
}

/// How long to wait for the reply to `req`: not at all for the calls whose
/// duration the daemon bounds itself (`QuiesceAll`; the bucket calls that
/// leave the daemon's call timeout: `backend add`, `volume import`, `detach`
/// and every `attach`: a plain one drains a backlog on the way, up to the
/// daemon's own bound, so the daemon always answers first; and `gc
/// --remote-scan`, whose LIST of a large bucket has no length of its own: the
/// daemon answers when the scan ends or the volume closes, and a CLI that
/// gave up earlier would report a failure while the scan went on). Everything
/// else waits `timeout`.
pub fn read_timeout(req: &Request, timeout: Duration) -> Option<Duration> {
    match req {
        Request::QuiesceAll
        | Request::BackendAdd(_)
        | Request::VolumeImport(_)
        | Request::Detach(_)
        | Request::Attach(_) => None,
        Request::Gc(g) if g.remote_scan => None,
        _ => Some(timeout),
    }
}

fn frame_err(e: FrameError) -> CliError {
    match e {
        FrameError::Eof | FrameError::Truncated { .. } => {
            CliError::Protocol("the daemon closed the connection".to_owned())
        }
        FrameError::Io(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            CliError::Protocol(
                "the daemon did not answer in time (raise --timeout if the operation is slow)"
                    .to_owned(),
            )
        }
        FrameError::Io(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            CliError::Protocol("the daemon closed the connection".to_owned())
        }
        other => CliError::Protocol(format!("control socket: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use lunix_iface::ctl::{
        Attach, BackendAdd, BackendRole, Detach, GcRequest, NameParam, VolumeImport,
    };

    use super::*;

    const T: Duration = Duration::from_secs(5);

    fn gc(remote_scan: bool) -> GcRequest {
        GcRequest {
            name: "v".into(),
            dry_run: false,
            remote_scan,
        }
    }

    #[test]
    fn long_calls_wait_without_a_timeout_and_the_rest_with_one() {
        let add = BackendAdd {
            name: "v".into(),
            url: "s3://b/p".into(),
            id: "main".into(),
            role: BackendRole::Authority,
            keep_store: false,
            ack_plain: false,
            accept_warnings: false,
        };
        let import = VolumeImport {
            name: "v".into(),
            url: "s3://b/p".into(),
            dir: "/d".into(),
            backend: None,
            credential: None,
            force: false,
        };
        let detach = Detach::from(NameParam { name: "v".into() });
        let waiting = Attach {
            name: "v".into(),
            wait_ms: Some(1),
            ..Attach::default()
        };
        let waiting_default = Attach {
            name: "v".into(),
            wait_default: true,
            ..Attach::default()
        };
        let plain = Attach {
            name: "v".into(),
            ..Attach::default()
        };
        for (what, req) in [
            ("quiesce", Request::QuiesceAll),
            ("add", Request::BackendAdd(add)),
            ("import", Request::VolumeImport(import)),
            ("detach", Request::Detach(detach)),
            ("attach --wait=DUR", Request::Attach(waiting)),
            ("attach --wait", Request::Attach(waiting_default)),
            ("attach", Request::Attach(plain)),
            ("gc --remote-scan", Request::Gc(gc(true))),
        ] {
            assert_eq!(read_timeout(&req, T), None, "{what}");
        }
        for (what, req) in [
            ("list", Request::VolumeList),
            ("ls", Request::BackendList(NameParam { name: "v".into() })),
            ("gc", Request::Gc(gc(false))),
        ] {
            assert_eq!(read_timeout(&req, T), Some(T), "{what}");
        }
    }
}
