//! Step 1: install the pending runs, ascending, one `adopt_run` each.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use lunix_format::index_run::TRAILER_LEN;
use lunix_format::{paths, RunId};
use lunix_iface::index::RunSource;
use lunix_iface::space::SpaceKind;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_iface::{Error, ErrorKind};
use lunix_s3::{Backend, ObjectKey, ReadClass};

use super::{locked, Halt, Retry, Step, WarmStop, Worker};

/// Why a fetch was cut short between two ranges.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cut {
    Stop,
    Fenced,
    Paused,
}

/// The stop flag and the lease, read before every range: a run may be tens of
/// GiB, and a stop, a detach or a fence must not wait for the end of it. The
/// reason is left in `hit`, and the source fails with `Closed`, so
/// `adopt_run` removes its staged file; the caller releases the reservation.
struct Gate<'a> {
    stop: &'a AtomicBool,
    authority: &'a dyn AuthorityState,
    hit: &'a Mutex<Option<Cut>>,
}

impl Gate<'_> {
    fn check(&self) -> lunix_iface::Result<()> {
        let cut = if self.stop.load(Ordering::Acquire) {
            Cut::Stop
        } else {
            match self.authority.fence() {
                FenceState::Live => return Ok(()),
                FenceState::Fenced => Cut::Fenced,
                FenceState::Claiming | FenceState::Fencing { .. } => Cut::Paused,
            }
        };
        *locked(self.hit) = Some(cut);
        Err(Error::Closed)
    }
}

/// Ranged reads of one run in the bucket. A run is bulk background work, so
/// every read is [`ReadClass::Gc`] (Q9): the demand lane stays free for the
/// guest's reads, and the prefetch lane for readahead (F9).
struct BucketRun<'a> {
    backend: &'a Backend,
    key: &'a ObjectKey,
    gate: Gate<'a>,
}

impl RunSource for BucketRun<'_> {
    fn read_range(&mut self, offset: u64, len: u64, out: &mut Vec<u8>) -> lunix_iface::Result<()> {
        self.gate.check()?;
        let end = offset
            .checked_add(len)
            .ok_or(Error::invalid("a run range overflows"))?;
        let got = self
            .backend
            .get_range(self.key, offset..end, ReadClass::Gc)?;
        if u64::try_from(got.len()).ok() != Some(len) {
            // A truncated response is a transport fault, not a bad run: the
            // fetch is tried again.
            return Err(Error::Io(std::io::Error::from(
                std::io::ErrorKind::UnexpectedEof,
            )));
        }
        out.extend_from_slice(&got);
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
        // A file an earlier pass renamed and died before the swap is verified
        // where it lies and installed: no second copy, nothing to reserve (the
        // startup accounting lists every run file). One that fails its checks
        // is fetched again below and replaced.
        match self.deps.index.adopt_local_run(id) {
            Ok(_) => {
                self.set(|s| s.runs_done += 1);
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) if e.kind() == ErrorKind::Corrupt => {
                tracing::warn!(run = ?id, "a local index run failed its checks; fetching it again");
            }
            Err(e) => return Err(run_halt(id, &e)),
        }
        self.fetch_remote(id)
    }

    fn fetch_remote(&self, id: RunId) -> Step {
        let scoped = self.deps.backend.for_volume(&self.deps.volume);
        let key = scoped
            .volume_key(&paths::index_run(id))
            .map_err(|e| run_halt(id, &e))?;
        let len = self.checked_len(id, &scoped, &key)?;
        // S5, R3: the whole run is reserved under `Index` before its first
        // window. The index counts the staged `.tmp` (`staged_bytes`), so a
        // true-up in the middle of the fetch keeps the charge; it becomes the
        // adopted run's own charge, and goes back on a failure. The true-up
        // is the authority: two short windows (a true-up between the staged
        // file's removal and the release, a manifest swap that fails after
        // the rename) leave `Index` low by `len` until the next one.
        // A gate that declines is pressure: the warmer gives way and tries
        // again.
        match self.deps.space.try_charge(SpaceKind::Index, len) {
            Ok(true) => {}
            Ok(false) => return Err(Halt::Retry(Retry::Space)),
            Err(e) => return Err(run_halt(id, &e)),
        }
        let hit = Mutex::new(None);
        let mut src = BucketRun {
            backend: &scoped,
            key: &key,
            gate: Gate {
                stop: &self.shared.stop,
                authority: self.deps.authority.as_ref(),
                hit: &hit,
            },
        };
        let done = self.adopt(id, len, &mut src);
        if done.is_err() {
            self.deps.space.release(SpaceKind::Index, len);
        }
        let cut = locked(&hit).take();
        match (done, cut) {
            (Err(_), Some(Cut::Stop)) => Err(Halt::Stop(WarmStop::Closed)),
            (Err(_), Some(Cut::Fenced)) => Err(Halt::Stop(WarmStop::Fenced)),
            (Err(_), Some(Cut::Paused)) => Err(Halt::Retry(Retry::Io)),
            (done, _) => done,
        }
    }

    /// The length of run `id` in the bucket, from a HEAD and the trailer's
    /// own statement of it. Kept across the retries of a declined
    /// reservation, so a full disk does not repeat two requests a slice.
    fn checked_len(&self, id: RunId, scoped: &Backend, key: &ObjectKey) -> Step<u64> {
        if let Some((done, len)) = *locked(&self.checked) {
            if done == id {
                return Ok(len);
            }
        }
        let len = scoped.head(key).map_err(|e| run_halt(id, &e))?.size;
        // The trailer states the length the run must have: a HEAD that says
        // otherwise is refused before a byte is reserved.
        let trailer = u64::try_from(TRAILER_LEN)
            .map_err(|_| Halt::Stop(WarmStop::Failed(ErrorKind::Invalid)))?;
        let tail_at = len
            .checked_sub(trailer)
            .ok_or(Halt::Stop(WarmStop::RunCorrupt(id)))?;
        let tail = scoped
            .get_range(key, tail_at..len, ReadClass::Gc)
            .map_err(|e| run_halt(id, &e))?;
        lunix_index::check_remote_trailer(id, len, &tail).map_err(|e| run_halt(id, &e))?;
        *locked(&self.checked) = Some((id, len));
        Ok(len)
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
