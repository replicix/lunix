//! Step 1: install the pending runs, ascending, one `adopt_run` each.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use lunix_format::index_run::TRAILER_LEN;
use lunix_format::{paths, RunId};
use lunix_iface::index::RunSource;
use lunix_iface::space::SpaceKind;
use lunix_iface::{Error, ErrorKind};
use lunix_s3::{Backend, ObjectKey, ReadClass};

use super::{Halt, Retry, Step, WarmStop, Worker};

/// Ranged reads of one run in the bucket. A run is bulk background work, so
/// every read is [`ReadClass::Gc`] (Q9): the demand lane stays free for the
/// guest's reads, and the prefetch lane for readahead (F9).
struct BucketRun<'a> {
    backend: &'a Backend,
    key: &'a ObjectKey,
}

impl RunSource for BucketRun<'_> {
    fn read_range(&mut self, offset: u64, len: u64, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        let end = offset
            .checked_add(len)
            .ok_or(Error::invalid("a run range overflows"))?;
        let got = self
            .backend
            .get_range(self.key, offset..end, ReadClass::Gc)?;
        if u64::try_from(got.len()).ok() != Some(len) {
            return Err(Error::Corrupt {
                what: "index run",
                detail: "the bucket returned a short range",
            });
        }
        out.extend_from_slice(&got);
        Ok(())
    }
}

/// The same reads from a run file an earlier pass left in `index/`.
struct LocalRun {
    file: File,
}

impl RunSource for LocalRun {
    fn read_range(&mut self, offset: u64, len: u64, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        let n = usize::try_from(len).map_err(|_| Error::invalid("a run range is too long"))?;
        let at = out.len();
        out.resize(at + n, 0);
        let buf = out
            .get_mut(at..)
            .ok_or(Error::invalid("a run range is out of the buffer"))?;
        self.file.read_exact_at(buf, offset)?;
        Ok(())
    }
}

/// How an error of a run's own fetch or checks ends the step: a run the chain
/// names that is gone or fails a check ends the thread (`RunCorrupt`), a
/// transient failure retries, the rest fails closed.
fn run_halt(id: RunId, e: &Error) -> Halt {
    match e.kind() {
        ErrorKind::NotFound | ErrorKind::Corrupt | ErrorKind::Auth => {
            Halt::Stop(WarmStop::RunCorrupt(id))
        }
        ErrorKind::Io | ErrorKind::Busy => Halt::Retry(Retry::Io),
        ErrorKind::NoSpace => Halt::Retry(Retry::Space),
        // The run left the pending list under the adopt (a reconcile
        // replaced the lazy state): the next pass re-derives it.
        ErrorKind::Refused => Halt::Retry(Retry::Io),
        ErrorKind::Closed => Halt::Stop(WarmStop::Closed),
        // Anything else, a kind added later too, fails closed.
        kind => Halt::Stop(WarmStop::Failed(kind)),
    }
}

impl Worker {
    /// Installs run `id`, which the manifest lists as pending.
    pub(super) fn fetch_run(&self, id: RunId) -> Step {
        let path = self.deps.index_dir.join(file_name(id));
        if let Some((mut src, len)) = open_local(&path).map_err(|_| Halt::Retry(Retry::Io))? {
            // A file an earlier pass renamed and died before the swap. Its
            // bytes are already in the ledger (the startup accounting lists
            // every run file), so nothing more is reserved. A file that fails
            // its checks is fetched again below.
            match self.adopt(id, len, &mut src) {
                Ok(()) => return Ok(()),
                Err(Halt::Stop(WarmStop::RunCorrupt(_))) => {
                    tracing::warn!(run = ?id, "a local index run failed its checks; fetching it again");
                }
                Err(h) => return Err(h),
            }
        }
        self.fetch_remote(id)
    }

    fn fetch_remote(&self, id: RunId) -> Step {
        let scoped = self.deps.backend.for_volume(&self.deps.volume);
        let key = scoped
            .volume_key(&paths::index_run(id))
            .map_err(|e| run_halt(id, &e))?;
        let len = scoped.head(&key).map_err(|e| run_halt(id, &e))?.size;
        // The trailer states the length the run must have: a HEAD that says
        // otherwise is refused before a byte is reserved.
        let trailer = u64::try_from(TRAILER_LEN)
            .map_err(|_| Halt::Stop(WarmStop::Failed(ErrorKind::Invalid)))?;
        let tail_at = len
            .checked_sub(trailer)
            .ok_or(Halt::Stop(WarmStop::RunCorrupt(id)))?;
        let tail = scoped
            .get_range(&key, tail_at..len, ReadClass::Gc)
            .map_err(|e| run_halt(id, &e))?;
        lunix_index::check_remote_trailer(id, len, &tail).map_err(|e| run_halt(id, &e))?;
        // S5, R3: the whole run is reserved under `Index` before its first
        // window. The index counts the staged `.tmp` (`staged_bytes`), so a
        // true-up in the middle of the fetch keeps the charge; it becomes the
        // adopted run's own charge, and goes back on a failure. A gate that
        // declines is pressure: the warmer gives way and tries again.
        match self.deps.space.try_charge(SpaceKind::Index, len) {
            Ok(true) => {}
            Ok(false) => return Err(Halt::Retry(Retry::Space)),
            Err(e) => return Err(run_halt(id, &e)),
        }
        let mut src = BucketRun {
            backend: &scoped,
            key: &key,
        };
        let done = self.adopt(id, len, &mut src);
        if done.is_err() {
            self.deps.space.release(SpaceKind::Index, len);
        }
        done
    }

    /// `adopt_run`, then the progress count.
    fn adopt(&self, id: RunId, len: u64, src: &mut dyn RunSource) -> Step {
        self.deps
            .index
            .adopt_run(id, len, src)
            .map_err(|e| run_halt(id, &e))?;
        self.set(|s| s.runs_done += 1);
        Ok(())
    }
}

/// The file name of run `id` inside `index/`.
fn file_name(id: RunId) -> String {
    let rel = paths::index_run(id);
    rel.rsplit('/').next().unwrap_or(&rel).to_owned()
}

/// The run file at `path`, if there is one, with its length.
fn open_local(path: &Path) -> std::io::Result<Option<(LocalRun, u64)>> {
    match File::open(path) {
        Ok(file) => {
            let len = file.metadata()?.len();
            Ok(Some((LocalRun { file }, len)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
