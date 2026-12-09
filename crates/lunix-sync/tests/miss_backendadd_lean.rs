//! S15: `backend add` refuses a backend on a lean volume (`id_len` 0) in a
//! keyed mode, before anything is written; a `plain` lean volume is not
//! refused, and a volume with a prefix never is.

mod backendadd_common;
mod chain_common;

use std::sync::Arc;

use backendadd_common::*;
use lunix_format::volume::VolumeDescriptor;
use lunix_format::{CommitSeq, CryptoMode, IdLen};
use lunix_iface::store::CommitStore;
use lunix_s3::doctor::Verdict;
use lunix_sync::backendadd::{AddError, BackendAdd, IntentStore, Preflight};
use lunix_testkit::{MemStore, MemStoreConfig};

/// A rig whose descriptor says `id_len`: the same chain and store, the
/// descriptor bytes re-encoded.
fn rig_with(mode: CryptoMode, id_len: IdLen) -> Rig {
    let mut rig = Rig::new(mode, 2);
    let mut d = VolumeDescriptor::decode(&rig.descriptor).expect("the rig's descriptor");
    d.id_len = id_len;
    let mut bytes = Vec::new();
    d.encode(&mut bytes).expect("encode");
    let store = MemStore::with_config(MemStoreConfig {
        uuid: chain_common::volume_uuid(),
        volume_bytes: bytes.clone(),
        mode,
        ..MemStoreConfig::default()
    });
    for (seq, item) in rig.items.iter().enumerate() {
        let seq = u64::try_from(seq).expect("small");
        CommitStore::put(&store, CommitSeq(seq), &item.bytes).expect("commit");
    }
    rig.dir = Arc::new(TestDir {
        inner: store,
        path: rig.dir.path.clone(),
    });
    rig.descriptor = bytes;
    rig
}

fn preflight(rig: &Rig) -> Result<Preflight, AddError> {
    let env = chain_common::Env::new();
    let probe = Arc::new(FixedProbe(Ok(Verdict::Authority)));
    let mut add = BackendAdd::open(
        rig.config(),
        rig.deps_with(&env.backend, probe, open_space()),
    )?;
    add.preflight().cloned()
}

fn assert_nothing_started(rig: &Rig) {
    assert_eq!(rig.intents.load().expect("load"), None);
    assert_eq!(rig.points.count("backendadd.begin"), 0);
}

#[test]
fn backend_add_refuses_lean_integrity() {
    let rig = rig_with(CryptoMode::Integrity, IdLen::Zero);
    let e = preflight(&rig).expect_err("a lean integrity volume");
    assert!(
        matches!(e, AddError::LeanKeyedVolume { mode: "integrity" }),
        "{e:?}"
    );
    assert!(e.to_string().contains("integrity"), "{e}");
    assert_nothing_started(&rig);
}

#[test]
fn backend_add_refuses_lean_encrypted() {
    let rig = rig_with(CryptoMode::Encrypted, IdLen::Zero);
    let e = preflight(&rig).expect_err("a lean encrypted volume");
    assert!(
        matches!(e, AddError::LeanKeyedVolume { mode: "encrypted" }),
        "{e:?}"
    );
    assert!(e.to_string().contains("encrypted"), "{e}");
    assert_nothing_started(&rig);
}

#[test]
fn lean_plain_with_backend_allowed() {
    let rig = rig_with(CryptoMode::Plain, IdLen::Zero);
    let pf = preflight(&rig).expect("a plain lean volume may have a backend");
    assert!(!pf.resumed);
    assert_eq!(rig.points.count("backendadd.begin"), 1);
}

#[test]
fn a_volume_with_an_id_prefix_is_never_refused() {
    for mode in [CryptoMode::Integrity, CryptoMode::Encrypted] {
        for id_len in [IdLen::Sixteen, IdLen::ThirtyTwo] {
            let rig = rig_with(mode, id_len);
            preflight(&rig).unwrap_or_else(|e| panic!("{mode:?} {id_len:?}: {e}"));
        }
    }
}

/// An intent that exists on a lean keyed volume (one written before the
/// preflight refused such volumes) is not resumed: the open stops with the
/// same typed error (review 30 N12).
#[test]
fn an_intent_on_a_lean_keyed_volume_is_not_resumed() {
    use lunix_iface::crypto::CommitCodec;
    use lunix_sync::backendadd::plan_for_open;

    // The intent comes from a plain lean volume, where the preflight allows it.
    let plain = rig_with(CryptoMode::Plain, IdLen::Zero);
    preflight(&plain).expect("a plain lean volume may have a backend");
    assert!(plain.intents.load().expect("load").is_some());

    for mode in [CryptoMode::Integrity, CryptoMode::Encrypted] {
        let keyed = rig_with(mode, IdLen::Zero);
        let codec: Arc<dyn CommitCodec> = keyed.vol.crypto.meta().clone();
        let e = plan_for_open(&*keyed.dir, &keyed.dir.inner, &*codec, &*plain.intents)
            .expect_err("a lean keyed volume");
        assert!(
            matches!(e, AddError::LeanKeyedVolume { .. }),
            "{mode:?}: {e:?}"
        );
    }
    // The plain volume itself still resumes.
    let codec: Arc<dyn CommitCodec> = plain.vol.crypto.meta().clone();
    plan_for_open(&*plain.dir, &plain.dir.inner, &*codec, &*plain.intents)
        .expect("a plain lean volume resumes");
}
