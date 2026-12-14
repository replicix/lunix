//! The bucket reader and the scan (design 6 and 7; B6 of review 41).
//!
//! [`BucketReader`] is the `RemoteObjects` port over a volume-scoped backend:
//! paged LISTs of `map/`, `index/`, `commits/` and `gc/`, and one HEAD. A
//! listing is a starting point and never proof of absence (R11): a key can be
//! missing from it (a cost) or lag behind a delete (the collector's own
//! recheck mark and the roots judge every candidate).
//!
//! [`Scanner`] runs a full listing of the four directories and keeps the
//! result in memory for the tenure:
//!
//! * a key that the strict parser ([`keys::classify`]) does not know for its
//!   directory is counted and never becomes a candidate (B6);
//! * a page error stops the scan and keeps what it has; the `commits/` half
//!   is then incomplete and [`ScanView::commits`] is `None`, so no commit is
//!   deleted in that pass (C10: the ascending rule needs every lower
//!   deletable commit in the map);
//! * stage C calls [`Scanner::forget`] for an id it deleted, so a deleted
//!   pack or commit is not listed again for the rest of the tenure, even by a
//!   scan whose pages were read before the DELETE (S4 of review 40).
//!
//! [`ScanStamp`] is `state/gc/remote-scan` (FZ4): the time of the last full
//! scan, a hint. Losing it costs one scan.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use lunix_format::{CommitSeq, ObjId, TimeMs};
use lunix_iface::clock::Clock;
use lunix_iface::gc::{RemoteDir, RemoteEntry, RemoteKey, RemoteObjects, RemotePage};
use lunix_iface::{Error, ErrorKind, Result};
use lunix_s3::Backend;

use super::keys::{self, Kind};

fn dir_prefix(dir: RemoteDir) -> &'static str {
    match dir {
        RemoteDir::Map => "map/",
        RemoteDir::Index => "index/",
        RemoteDir::Commits => "commits/",
        RemoteDir::Gc => "gc/",
    }
}

/// `RemoteObjects` over a backend scoped to the volume.
#[derive(Clone, Debug)]
pub struct BucketReader {
    backend: Backend,
    unlisted: Arc<AtomicU64>,
}

impl BucketReader {
    /// A reader over `backend` (`Backend::for_volume`).
    pub fn new(backend: Backend) -> Self {
        Self {
            backend,
            unlisted: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Listed keys that were not a valid key at all (control characters, a
    /// nested path): dropped from the page and counted here.
    pub fn invalid_keys(&self) -> u64 {
        self.unlisted.load(Ordering::Relaxed)
    }
}

/// The object directories of one volume as a LIST saw them, with sizes
/// (M17 A2: the compare of the local sealed objects with the bucket).
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ObjectInventory {
    /// `segments/` ids with their sizes.
    pub segments: BTreeMap<ObjId, u64>,
    /// `map/` ids with their sizes.
    pub packs: BTreeMap<ObjId, u64>,
    /// `index/` ids with their sizes.
    pub runs: BTreeMap<ObjId, u64>,
    /// Keys the strict parser did not know for their directory (counted,
    /// never an object).
    pub unknown: u64,
}

impl BucketReader {
    /// A complete LIST of `segments/`, `map/` and `index/`, every page of each
    /// (no new request kind: the same paged LIST as the scan, one more
    /// prefix). `stop` is asked between pages: a `true` ends the call with
    /// `Closed`, so an inventory that was cut short is an error and never a
    /// smaller set that could read as "complete".
    ///
    /// # Errors
    /// The first page error; `Closed` when `stop` fired; `Refused` for a
    /// cursor that did not advance.
    pub fn inventory(&self, stop: &dyn Fn() -> bool) -> Result<ObjectInventory> {
        let mut out = ObjectInventory::default();
        for (prefix, kind) in [
            ("segments/", Kind::Segment),
            ("map/", Kind::Pack),
            ("index/", Kind::Run),
        ] {
            let mut cursor: Option<String> = None;
            loop {
                if stop() {
                    return Err(Error::Closed);
                }
                let limit = self.backend.asynch().config().list_max;
                let page = self.backend.list(prefix, cursor.as_deref(), limit)?;
                for e in page.entries {
                    let parsed = keys::classify(&e.key).filter(|p| p.kind == kind);
                    let id = parsed.and_then(|p| ObjId::from_raw(p.raw).ok());
                    match (kind, id) {
                        (Kind::Segment, Some(id)) => out.segments.insert(id, e.size),
                        (Kind::Pack, Some(id)) => out.packs.insert(id, e.size),
                        (Kind::Run, Some(id)) => out.runs.insert(id, e.size),
                        _ => {
                            out.unknown = out.unknown.saturating_add(1);
                            None
                        }
                    };
                }
                match page.next {
                    Some(next) if cursor.as_deref().is_some_and(|c| next.as_str() <= c) => {
                        return Err(Error::Refused {
                            why: "the LIST cursor did not advance",
                        })
                    }
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
        }
        Ok(out)
    }
}

impl RemoteObjects for BucketReader {
    fn list_page(&self, dir: RemoteDir, after: Option<&str>) -> Result<RemotePage> {
        let limit = self.backend.asynch().config().list_max;
        let page = self.backend.list(dir_prefix(dir), after, limit)?;
        let mut entries = Vec::with_capacity(page.entries.len());
        for e in page.entries {
            match RemoteKey::new(e.key) {
                Ok(key) => entries.push(RemoteEntry { key, size: e.size }),
                Err(_) => {
                    self.unlisted.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        Ok(RemotePage {
            entries,
            next: page.next,
        })
    }

    fn head(&self, key: &RemoteKey) -> Result<Option<u64>> {
        let object = self.backend.volume_key(key.as_str())?;
        match self.backend.head(&object) {
            Ok(info) => Ok(Some(info.size)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// What a scan keeps, by kind. Sizes are the listed sizes: a hint that
/// chooses and weighs, never evidence.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ScanView {
    /// `map/` ids with their sizes.
    pub packs: BTreeMap<ObjId, u64>,
    /// `index/` ids with their sizes.
    pub runs: BTreeMap<ObjId, u64>,
    /// `commits/` seqs with their sizes; `None` when the listing did not
    /// finish (or no scan ran): no commit is deleted then (C10).
    pub commits: Option<BTreeMap<CommitSeq, u64>>,
    /// `gc/` pass numbers, ascending.
    pub evidence: Vec<u64>,
    /// Keys the strict parsers did not know (counted, never candidates).
    pub unknown: u64,
    /// True when every directory listed to its end.
    pub complete: bool,
    /// `Clock::monotonic` when the scan began; `None` before the first scan.
    pub started: Option<Duration>,
}

#[derive(Default)]
struct Inner {
    view: ScanView,
    /// Ids deleted while a scan was running: a page read before the DELETE
    /// must not bring them back.
    deleted_during: HashSet<RemoteKey>,
    running: bool,
}

/// The scan set of one tenure.
pub struct Scanner {
    objs: Arc<dyn RemoteObjects>,
    clock: Arc<dyn Clock>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for Scanner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scanner").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// One directory's pages, to the end or to the first error.
fn list_dir(
    objs: &dyn RemoteObjects,
    dir: RemoteDir,
    mut keep: impl FnMut(&RemoteEntry),
) -> Result<()> {
    let mut cursor: Option<String> = None;
    loop {
        let page = objs.list_page(dir, cursor.as_deref())?;
        page.entries.iter().for_each(&mut keep);
        match page.next {
            // A cursor that does not move would loop for ever.
            Some(next) if cursor.as_deref().is_some_and(|c| next.as_str() <= c) => {
                return Err(Error::Refused {
                    why: "the LIST cursor did not advance",
                })
            }
            Some(next) => cursor = Some(next),
            None => return Ok(()),
        }
    }
}

impl Scanner {
    /// A scanner over `objs`; `clock` stamps the scans.
    pub fn new(objs: Arc<dyn RemoteObjects>, clock: Arc<dyn Clock>) -> Self {
        Self {
            objs,
            clock,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// The scan set as it stands (a copy).
    pub fn view(&self) -> ScanView {
        lock(&self.inner).view.clone()
    }

    /// Lists the four directories and replaces the scan set. A directory that
    /// fails keeps what it read; the first error is returned after the set is
    /// stored, so the caller sees both. One scan at a time.
    ///
    /// # Errors
    /// `Busy` when a scan is running; the first page error otherwise.
    pub fn run(&self) -> Result<ScanView> {
        {
            let mut inner = lock(&self.inner);
            if inner.running {
                return Err(Error::Busy {
                    what: "remote scan",
                });
            }
            inner.running = true;
            inner.deleted_during.clear();
        }
        let started = self.clock.monotonic();
        let mut view = ScanView {
            started: Some(started),
            ..ScanView::default()
        };
        let mut first_err: Option<Error> = None;
        let mut commits = BTreeMap::new();
        let mut commits_ok = false;
        for dir in [
            RemoteDir::Map,
            RemoteDir::Index,
            RemoteDir::Commits,
            RemoteDir::Gc,
        ] {
            let result = list_dir(self.objs.as_ref(), dir, |e| {
                Self::take(&mut view, &mut commits, dir, e);
            });
            match result {
                Ok(()) => {
                    if dir == RemoteDir::Commits {
                        commits_ok = true;
                    }
                }
                Err(e) => {
                    tracing::warn!(?dir, error = %e, "remote scan stopped: what was read is kept");
                    first_err.get_or_insert(e);
                }
            }
        }
        view.evidence.sort_unstable();
        view.evidence.dedup();
        view.complete = first_err.is_none();
        let mut inner = lock(&self.inner);
        // Stage C removed these while the pages were being read.
        let gone: Vec<RemoteKey> = inner.deleted_during.drain().collect();
        for key in &gone {
            Self::drop_key(&mut view, &mut commits, key);
        }
        view.commits = commits_ok.then_some(commits);
        inner.view = view.clone();
        inner.running = false;
        drop(inner);
        match first_err {
            Some(e) => Err(e),
            None => Ok(view),
        }
    }

    fn take(
        view: &mut ScanView,
        commits: &mut BTreeMap<CommitSeq, u64>,
        dir: RemoteDir,
        e: &RemoteEntry,
    ) {
        let want = match dir {
            RemoteDir::Map => Kind::Pack,
            RemoteDir::Index => Kind::Run,
            RemoteDir::Commits => Kind::Commit,
            RemoteDir::Gc => Kind::Evidence,
        };
        let known = keys::classify(e.key.as_str()).filter(|p| p.kind == want);
        let Some(parsed) = known else {
            view.unknown = view.unknown.saturating_add(1);
            return;
        };
        match parsed.kind {
            Kind::Pack | Kind::Run => {
                let Ok(id) = ObjId::from_raw(parsed.raw) else {
                    view.unknown = view.unknown.saturating_add(1);
                    return;
                };
                let target = if parsed.kind == Kind::Pack {
                    &mut view.packs
                } else {
                    &mut view.runs
                };
                target.insert(id, e.size);
            }
            Kind::Commit => {
                commits.insert(CommitSeq(parsed.raw), e.size);
            }
            Kind::Evidence => view.evidence.push(parsed.raw),
            // `want` is never a segment: the scan lists no `segments/`.
            Kind::Segment => view.unknown = view.unknown.saturating_add(1),
        }
    }

    fn drop_key(view: &mut ScanView, commits: &mut BTreeMap<CommitSeq, u64>, key: &RemoteKey) {
        let Some(parsed) = keys::classify(key.as_str()) else {
            return;
        };
        match parsed.kind {
            Kind::Pack => {
                if let Ok(id) = ObjId::from_raw(parsed.raw) {
                    view.packs.remove(&id);
                }
            }
            Kind::Run => {
                if let Ok(id) = ObjId::from_raw(parsed.raw) {
                    view.runs.remove(&id);
                }
            }
            Kind::Commit => {
                commits.remove(&CommitSeq(parsed.raw));
            }
            Kind::Evidence => view.evidence.retain(|&p| p != parsed.raw),
            Kind::Segment => {}
        }
    }

    /// Stage C: `key` was deleted (or an authenticated 404 closed it). It is
    /// removed from the scan set now, and from the scan that is running.
    pub fn forget(&self, key: &RemoteKey) {
        let mut inner = lock(&self.inner);
        if inner.running {
            inner.deleted_during.insert(key.clone());
        }
        let Inner { view, .. } = &mut *inner;
        let mut commits = view.commits.take();
        match commits.as_mut() {
            Some(c) => Self::drop_key(view, c, key),
            None => {
                let mut none = BTreeMap::new();
                Self::drop_key(view, &mut none, key);
            }
        }
        view.commits = commits;
    }
}

/// `state/gc/remote-scan`: when the last full scan began, as wall time in
/// milliseconds (FZ4, a hint: a missing, damaged or foreign file means "scan
/// now"; a wall clock that stepped costs one scan or delays one, never a
/// delete).
#[derive(Clone, Debug)]
pub struct ScanStamp {
    path: PathBuf,
}

const STAMP_VERSION: u8 = 1;
const STAMP_BODY: usize = 1 + 8;

impl ScanStamp {
    /// The stamp of the volume directory `dir`.
    pub fn new(dir: &Path) -> Self {
        Self {
            path: dir.join("state").join("gc").join("remote-scan"),
        }
    }

    /// The stamp; `None` when absent or damaged.
    ///
    /// # Errors
    /// `Io` for a read that failed for another reason than absence.
    pub fn load(&self) -> Result<Option<TimeMs>> {
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(decode_stamp(&bytes))
    }

    /// Replaces the stamp durably (temp file, `fdatasync`, rename, directory
    /// `fsync`).
    ///
    /// # Errors
    /// `Io`.
    pub fn store(&self, at: TimeMs) -> Result<()> {
        let dir = self.path.parent().ok_or(Error::Invalid {
            why: "state/gc/remote-scan has no parent",
        })?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("remote-scan.tmp");
        let mut body = Vec::with_capacity(STAMP_BODY + 32);
        body.push(STAMP_VERSION);
        body.extend_from_slice(&at.0.to_le_bytes());
        let sum = blake3::hash(&body);
        body.extend_from_slice(sum.as_bytes());
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&body)?;
            f.sync_data()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    /// True when a scan is due at wall time `now`: no usable stamp, or the
    /// stamp is `every` or more in the past. A stamp in the future (a clock
    /// that stepped back) is due too.
    ///
    /// # Errors
    /// `Io`.
    pub fn due(&self, now: TimeMs, every: Duration) -> Result<bool> {
        let Some(at) = self.load()? else {
            return Ok(true);
        };
        let every_ms = u64::try_from(every.as_millis()).unwrap_or(u64::MAX);
        Ok(at.0 > now.0 || now.0.saturating_sub(at.0) >= every_ms)
    }
}

fn decode_stamp(b: &[u8]) -> Option<TimeMs> {
    if b.len() != STAMP_BODY + 32 || b.first() != Some(&STAMP_VERSION) {
        return None;
    }
    let (body, sum) = b.split_at(STAMP_BODY);
    if blake3::hash(body).as_bytes() != sum {
        return None;
    }
    let ms = u64::from_le_bytes(body.get(1..9)?.try_into().ok()?);
    Some(TimeMs(ms))
}
