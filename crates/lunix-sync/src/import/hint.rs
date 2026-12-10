//! Steps 4 and 5 of an import (§3): the notice, and the size hint of the
//! index runs the warmer will fetch.

use lunix_format::{paths, RunId, VolumeUuid};
use lunix_s3::Backend;

/// What an import tells the operator. The caller prints it (a library does
/// not) and the import logs it.
pub const NOTICE: &str = "rollback cannot be detected on a host with no floor; \
the attach needs the credential again, and a boot-time attach fails without it; \
no key material is written to this host by the import";

/// The index the warmer will fetch, as far as HEAD says.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RunHint {
    /// Sum of the `Content-Length` of the runs whose HEAD answered. A hint
    /// (rule 2): it sizes a bar, it authenticates nothing.
    pub bytes: u64,
    /// Runs whose HEAD failed; their size is unknown.
    pub unsized_runs: usize,
}

/// One HEAD per pending run, the only requests an import sends to `index/`.
/// A failure is logged and counted, never an error: the run is fetched, and
/// checked, by the warmer.
pub(crate) fn size_runs(backend: &Backend, volume: &VolumeUuid, runs: &[RunId]) -> RunHint {
    let scoped = backend.for_volume(volume);
    let mut hint = RunHint::default();
    for id in runs {
        let head = scoped
            .volume_key(&paths::index_run(*id))
            .and_then(|key| scoped.head(&key));
        match head {
            Ok(info) => hint.bytes = hint.bytes.saturating_add(info.size),
            Err(error) => {
                hint.unsized_runs += 1;
                tracing::warn!(run = ?id, %error, "could not size an index run");
            }
        }
    }
    hint
}
