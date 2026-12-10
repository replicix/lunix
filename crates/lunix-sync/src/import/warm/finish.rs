//! Step 4: end the lazy state.

use lunix_iface::ErrorKind;

use super::{halt_index, Halt, Retry, Step, WarmPhase, Worker};

impl Worker {
    /// `finish_lazy`: one manifest swap, allowed only when no run is pending
    /// and every segment of the absorb list is covered. GC may run after it.
    pub(super) fn finish(&self) -> Step {
        self.set(|s| s.phase = WarmPhase::Finishing);
        self.deps.index.finish_lazy().map_err(|e| match e.kind() {
            // Work the index still counts (the lazy state changed under the
            // warmer, or may have been lost): derive it again, never finish.
            ErrorKind::Refused => Halt::Retry(Retry::Io),
            _ => halt_index(e),
        })
    }
}
