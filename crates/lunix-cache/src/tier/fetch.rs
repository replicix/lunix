//! The fetcher: the tier's only door to the bucket (M10, C1).
//!
//! It sits on the async twin of the backend (`Backend::asynch`) so that the
//! flights, the waiters' deadlines and the tests under paused time all run on
//! one runtime. It never PUTs, DELETEs or sends a conditional request: it
//! reads. A read is one ranged GET of exactly the bytes asked for (the
//! backend checks the length), a whole-object GET, or a HEAD for a size.
//!
//! # Errors (M3)
//!
//! A remote or timeout error carries **no OS error code**. The engine reads
//! `Error::Io` with `EIO` (5) or `EROFS` (30) as the host's own disk failing
//! and goes fatal or read-only; a bucket that is slow or down must never look
//! like that. The backend's errors are `io::Error::new(kind, ..)` already;
//! [`remote_error`] makes sure of it for anything else, and every error this
//! crate builds for a remote cause obeys the same rule.

use std::io;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use lunix_format::segment::ContainerKind;
use lunix_format::{ObjId, VolumeUuid};
use lunix_iface::{Error, Result};
use lunix_s3::{AsyncBackend, ObjectKey, ReadClass};

use super::footer::object_name;
use super::stats::{add, bump, Counters};

/// The error of a wait that gave up: a timeout kind, no OS code (M3).
pub(crate) fn timeout_error() -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "remote read timed out",
    ))
}

/// A remote failure without a cause of its own to report.
pub(crate) fn remote_failed() -> Error {
    Error::Io(io::Error::other("remote read failed"))
}

/// `e` with any OS error code removed from an `Io` (M3): the kind stays, the
/// code goes.
pub(crate) fn remote_error(e: Error) -> Error {
    match e {
        Error::Io(io) if io.raw_os_error().is_some() => {
            Error::Io(io::Error::new(io.kind(), "remote i/o failed"))
        }
        other => other,
    }
}

/// The reads the tier makes of one volume's bucket.
#[derive(Clone, Debug)]
pub struct Fetcher {
    be: AsyncBackend,
    counters: Arc<Counters>,
}

impl Fetcher {
    /// A fetcher over `backend`, scoped to `volume`.
    pub(crate) fn new(
        backend: &AsyncBackend,
        volume: &VolumeUuid,
        counters: Arc<Counters>,
    ) -> Self {
        Self {
            be: backend.for_volume(volume),
            counters,
        }
    }

    /// The largest single read the backend allows.
    pub fn range_max(&self) -> u64 {
        self.be.config().range_max
    }

    /// The bucket key of container `id`.
    ///
    /// # Errors
    /// The backend's, for a name it cannot key.
    pub fn key(&self, kind: ContainerKind, id: ObjId) -> Result<ObjectKey> {
        self.be.volume_key(&object_name(kind, id))
    }

    /// Exactly the bytes of `range`. The backend refuses other bytes
    /// (`Corrupt`) and a range past the end of the object; the length is
    /// checked again here, never taken from the response.
    ///
    /// # Errors
    /// The backend's error without an OS code; `Corrupt` for a response of
    /// another length.
    pub async fn range(
        &self,
        key: &ObjectKey,
        range: Range<u64>,
        class: ReadClass,
    ) -> Result<Bytes> {
        let want = range.end.checked_sub(range.start).ok_or(Error::Invalid {
            why: "reversed byte range",
        })?;
        let got = match self.be.get_range(key, range, class).await {
            Ok(b) => b,
            Err(e) => {
                bump(&self.counters.remote_errors);
                return Err(remote_error(e));
            }
        };
        if u64::try_from(got.len()).ok() != Some(want) {
            return Err(Error::Corrupt {
                what: "object",
                detail: "response differs from the requested range",
            });
        }
        bump(&self.counters.remote_gets);
        add(&self.counters.remote_bytes, want);
        Ok(got)
    }

    /// The whole object, at most `max_len` bytes.
    ///
    /// # Errors
    /// The backend's error without an OS code.
    pub async fn whole(&self, key: &ObjectKey, class: ReadClass, max_len: u64) -> Result<Bytes> {
        match self.be.get_with(key, class, max_len).await {
            Ok(got) => {
                bump(&self.counters.remote_whole_gets);
                add(
                    &self.counters.remote_bytes,
                    u64::try_from(got.body.len()).unwrap_or(u64::MAX),
                );
                Ok(got.body)
            }
            Err(e) => {
                bump(&self.counters.remote_errors);
                Err(remote_error(e))
            }
        }
    }

    /// The size of the object (a HEAD; rule 7 allows it for a size).
    ///
    /// # Errors
    /// The backend's error without an OS code.
    pub async fn head(&self, key: &ObjectKey) -> Result<u64> {
        match self.be.head(key).await {
            Ok(info) => {
                bump(&self.counters.remote_heads);
                Ok(info.size)
            }
            Err(e) => {
                bump(&self.counters.remote_errors);
                Err(remote_error(e))
            }
        }
    }

    /// One page of the listing of `segments/` (class `Gc`).
    ///
    /// # Errors
    /// The backend's error without an OS code.
    pub async fn list_segments(&self, after: Option<&str>) -> Result<lunix_s3::ListPage> {
        let limit = self.be.config().list_max;
        self.be
            .list("segments/", after, limit)
            .await
            .map_err(remote_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_os_code_is_removed() {
        for code in [5, 30] {
            let e = remote_error(Error::Io(io::Error::from_raw_os_error(code)));
            let Error::Io(io) = e else {
                panic!("not an Io error")
            };
            assert_eq!(io.raw_os_error(), None, "code {code} survived");
        }
    }

    #[test]
    fn a_timeout_has_no_os_code() {
        let Error::Io(io) = timeout_error() else {
            panic!("not an Io error")
        };
        assert_eq!(io.raw_os_error(), None);
        assert_eq!(io.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn other_errors_pass() {
        assert!(matches!(
            remote_error(Error::NotFound { what: "object" }),
            Error::NotFound { .. }
        ));
    }
}
