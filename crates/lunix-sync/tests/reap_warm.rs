//! M14 run F2, the M13 half of `phase1_history_two_takeovers_orphan_entries_resolve`
//! (design 4 P5, residue): "a host that adopts a foreign tip resolves through
//! an index derived from that tip's `index_packs` and footers". An entry whose
//! hinted segment is gone is found by the **prefix of its id**. Two hosts
//! import the same bucket one after the other (two takeovers), each warms its
//! own real `LsmIndex` from the runs and the footers of the window, and on
//! both of them every id the window holds resolves by prefix to the copy that
//! the bucket still has, whatever the (stale) hint of an older entry says.
//!
//! The collector's side, a mark over such an entry, is in `lunix-gc`
//! (`tests/remote_zombie.rs`).

#[path = "import_common/build.rs"]
mod build;
mod chain_common;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/warm.rs"]
mod warm;

use std::sync::Arc;

use lunix_format::{CryptoMode, IdPrefix};
use lunix_iface::index::{ChunkIndex, IndexMode};
use lunix_sync::import::{NoWarmPoints, WarmPhase, Warmer};
use policy::CHUNKS;
use warm::*;

/// One host's takeover: import, then warm to the end.
fn warmed_host(mode: CryptoMode, chunk: u32) -> (Fixture, Arc<lunix_index::LsmIndex>) {
    let fx = Fixture::new(mode, chunk);
    let ix = fx.open_index();
    assert_eq!(ix.mode(), IndexMode::Lazy, "an imported index starts lazy");
    let w = Warmer::start(fx.deps(ix.clone(), Arc::new(NoWarmPoints))).expect("start");
    settle(&w, ended);
    let s = w.wait();
    assert_eq!(s.phase, WarmPhase::Done, "{s}");
    assert_eq!(ix.mode(), IndexMode::Complete, "the warm finished");
    (fx, ix)
}

#[test]
fn warmed_index_of_a_foreign_tip_resolves_orphan_ids_on_two_hosts() {
    for mode in [
        CryptoMode::Plain,
        CryptoMode::Integrity,
        CryptoMode::Encrypted,
    ] {
        let chunk = CHUNKS[0];
        let hosts = [warmed_host(mode, chunk), warmed_host(mode, chunk)];
        let id_len = hosts[0].0.w.desc.id_len;
        let want = sorted(expected_entries());
        assert!(want.len() >= 8, "state exists before the property");
        for (n, (_fx, ix)) in hosts.iter().enumerate() {
            assert_eq!(entries(&**ix), want, "{mode:?} host {n}: the whole window");
            for (id, hint) in &want {
                // The entry of an older FULL hints a segment that is gone;
                // the prefix of its id still finds the copy the index holds.
                let found = ix
                    .get_by_prefix(&IdPrefix::of(id, id_len))
                    .expect("prefix lookup");
                assert!(
                    found.iter().any(|c| c.id == *id && c.hint == *hint),
                    "{mode:?} host {n}: {id:?} does not resolve to {hint:?}: {found:?}"
                );
            }
        }
        assert_eq!(
            entries(&*hosts[0].1),
            entries(&*hosts[1].1),
            "{mode:?}: the two takeovers derive the same index"
        );
    }
}
