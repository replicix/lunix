//! The only way this check touches the bucket: `get`, `get_range`, `head` and
//! `list` of the blocking [`Backend`]. Nothing here (or anywhere under
//! `bucket/`) names a PUT, a DELETE or a multipart call; the tests assert the
//! same from the op log.

use std::cell::Cell;
use std::ops::Range;
use std::time::{Duration, Instant};

use bytes::Bytes;
use lunix_iface::{Error, ErrorKind};
use lunix_s3::{Backend, ListPage, ObjectKey, ReadClass};

use crate::code;
use crate::report::Finding;

/// Bulk reads are paced to `rate` bytes a second when one is given.
pub(super) struct Reader<'a> {
    backend: &'a Backend,
    rate: Option<u64>,
    started: Instant,
    bytes: Cell<u64>,
    requests: Cell<u64>,
}

impl<'a> Reader<'a> {
    pub(super) fn new(backend: &'a Backend, rate: Option<u64>) -> Self {
        Self {
            backend,
            rate: rate.filter(|r| *r > 0),
            started: Instant::now(),
            bytes: Cell::new(0),
            requests: Cell::new(0),
        }
    }

    pub(super) fn backend(&self) -> &Backend {
        self.backend
    }

    /// The most bytes one ranged GET may ask for (the backend's own bound).
    pub(super) fn range_max(&self) -> u64 {
        self.backend.asynch().config().range_max
    }

    /// The most keys one LIST page returns.
    pub(super) fn list_max(&self) -> usize {
        self.backend.asynch().config().list_max
    }

    fn count(&self) {
        self.requests.set(self.requests.get().saturating_add(1));
    }

    /// Sleeps until `n` more bytes are within the rate.
    fn pace(&self, n: u64) {
        let total = self.bytes.get().saturating_add(n);
        self.bytes.set(total);
        let Some(rate) = self.rate else { return };
        let due = Duration::from_micros(total.saturating_mul(1_000_000) / rate);
        if let Some(wait) = due.checked_sub(self.started.elapsed()) {
            std::thread::sleep(wait);
        }
    }

    /// The whole object `rel`, at most `cap` bytes.
    pub(super) fn get(&self, rel: &str, cap: u64) -> Result<Vec<u8>, Error> {
        let key = self.backend.volume_key(rel)?;
        self.fetch(&key, cap)
    }

    /// One whole-object GET, counted and paced: every GET of the check goes
    /// through here.
    fn fetch(&self, key: &ObjectKey, cap: u64) -> Result<Vec<u8>, Error> {
        self.count();
        let got = self.backend.get(key, cap)?;
        self.pace(u64::try_from(got.body.len()).unwrap_or(u64::MAX));
        Ok(got.body.to_vec())
    }

    /// The family keyring of `family`, at most `cap` bytes (it lives beside
    /// the volumes, not under one).
    pub(super) fn keyring(
        &self,
        family: &lunix_format::FamilyId,
        cap: u64,
    ) -> Result<Vec<u8>, Error> {
        let key = self.backend.keyring_key(family)?;
        self.fetch(&key, cap)
    }

    /// Exactly the bytes of `range` of object `rel`.
    pub(super) fn range(&self, rel: &str, range: Range<u64>) -> Result<Bytes, Error> {
        let key = self.backend.volume_key(rel)?;
        self.count();
        let body = self.backend.get_range(&key, range, ReadClass::Gc)?;
        self.pace(u64::try_from(body.len()).unwrap_or(u64::MAX));
        Ok(body)
    }

    /// One LIST page of `dir` (`segments/`, ...).
    pub(super) fn list(&self, dir: &str, after: Option<&str>) -> Result<ListPage, Error> {
        self.count();
        self.backend.list(dir, after, self.list_max())
    }
}

/// True when a read failed because the object is not there.
pub(super) fn not_found(e: &Error) -> bool {
    e.kind() == ErrorKind::NotFound
}

/// A read that failed for a reason that says nothing about the bucket's
/// contents.
pub(super) fn read_failed(object: &str, op: &str, e: &Error) -> Finding {
    Finding::new(code::IO, object, format!("{op}: {e}"))
}
