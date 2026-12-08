//! M9 C14: `add_zero_commit_chain`, a volume that has only its genesis. The
//! EPOCH lands at 1, the CONFIG at 2, nothing is copied but the commits, and
//! the bucket is a volume another host discovers and verifies.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::Arc;

use backendadd_common::*;
use flip::*;
use lunix_format::commit::Commit;
use lunix_format::{paths, CommitSeq};
use lunix_iface::store::CommitStore;
use lunix_sync::backendadd::{IntentStore, MemIntentStore, Progress};
use lunix_sync::chain::discover_and_verify;
use lunix_sync::publish::PublishState;

#[test]
fn add_zero_commit_chain() {
    for mode in all_modes() {
        let l = Local::new(mode, 64, 2);
        let r = l.open();
        assert_eq!(
            CommitStore::tip(&r.store).expect("tip"),
            Some(CommitSeq(0)),
            "{mode:?}: genesis only"
        );
        let host = l.rig.host("a");
        let intents = Arc::new(MemIntentStore::new());
        let deps = l.add_deps(&r, intents.clone(), &host, open_space());
        let mut add = open_run(&l, l.add_config(), deps);
        let mut config_slot = None;
        for _ in 0..256 {
            match add.step_with(&l.eng(&r.engine)).expect("step") {
                Progress::EpochClaimed { seq } => assert_eq!(seq, 1, "{mode:?}: EPOCH at 1"),
                Progress::Done { config_slot: s } => {
                    config_slot = Some(s);
                    break;
                }
                Progress::Stuck { reason } => panic!("{mode:?}: stuck {reason:?}"),
                _ => {}
            }
        }
        assert_eq!(config_slot, Some(2), "{mode:?}: CONFIG at 2");
        let f = add.finish().expect("done");

        let tip = CommitStore::tip(&r.store).expect("tip").expect("a commit");
        assert_eq!(tip, CommitSeq(2), "{mode:?}");
        let codec = l.codec();
        let kinds: Vec<_> = (0..=2)
            .map(|s| {
                let bytes = CommitStore::get(&r.store, CommitSeq(s)).expect("local");
                let on_bucket = host
                    .backend
                    .volume_key(&paths::commit(CommitSeq(s)))
                    .ok()
                    .and_then(|k| host.backend.get(&k, 1 << 24).ok())
                    .map(|g| g.body.to_vec());
                assert_eq!(on_bucket.as_deref(), Some(&bytes[..]), "{mode:?}: {s}");
                matches!(
                    codec.open_commit(CommitSeq(s), &bytes).expect("opens"),
                    Commit::Full(_)
                )
            })
            .collect();
        assert_eq!(
            kinds,
            vec![true, false, false],
            "{mode:?}: FULL, EPOCH, CONFIG"
        );
        // Nothing live to copy: no segment, pack or run on the bucket.
        assert!(data_keys(&host.backend).is_empty(), "{mode:?}");
        // The bucket is a volume.
        let volume_hash = codec.object_hash(&descriptor_bytes(mode));
        let found = discover_and_verify(&l.rig.env.fresh_store(), &*codec, &volume_hash);
        let state = f.publisher.state();
        let ok = found.map(|(f, v)| (f.seq.0, v.tip.seq.0));
        stack::with_clock_kick(&l.rig.clock, || f.publisher.shutdown());
        l.pumped(|| f.authority.stop_renewer());
        assert_eq!(ok.expect("the bucket verifies"), (2, 2), "{mode:?}");
        assert_eq!(state, PublishState::Live, "{mode:?}");
        assert!(intents.load().expect("load").is_none(), "{mode:?}");
    }
}
