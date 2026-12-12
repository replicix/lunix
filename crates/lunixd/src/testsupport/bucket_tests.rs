//! Tests of the bucket test support: the host handles, the factory, the
//! `with_backend` builder over the real add and the production live set.
//!
//! `cargo test -p lunixd --features testsupport --lib testsupport::bucket`

use std::collections::BTreeSet;

use lunix_format::{paths, CommitSeq, CryptoMode, TimeMs};
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::crypto::CommitCodec;
use lunix_iface::store::{CommitStore, VolumeDir};
use lunix_s3fault::{Calls, ClockOffset, Fault, OpKind, Outcome};
use lunix_sync::backendadd::{AddError, LiveSetSource};
use lunix_sync::chain::{discover_and_verify, RemoteCommitStore};

use super::*;
use crate::testsupport::{payload, Driver, Scratch};

fn builder(parent: &std::path::Path) -> VolumeBuilder {
    VolumeBuilder::new(parent)
        .mode(CryptoMode::Integrity)
        .chunk_size(16 << 10)
        .size_bytes(4 << 20)
        .small_journal(4)
        .manual()
}

/// Writes `chunks` chunks and cuts, `cuts` times over.
fn fill(stack: &VolumeStack, chunks: u64, cuts: u64) {
    let mut d = Driver::new(stack).expect("driver");
    for k in 0..cuts {
        for c in 0..chunks {
            let at = (k * chunks + c) * (16 << 10);
            let st = d.write(0, at, &payload(7 + k * chunks + c, 16 << 10), false);
            assert!(st.is_ok(), "write {c}: {st:?}");
        }
        match stack.engine.commit_now(true).expect("cut") {
            lunix_engine::CommitOutcome::Committed { .. } => {}
            other => panic!("not committed: {other:?}"),
        }
    }
}

/// The tip the bucket verifies to, read through `host`'s own handle.
fn verified_tip(host: &HostBucket, vol: &BackendVolume) -> CommitSeq {
    let backend = host
        .open(
            "main",
            "s3://test-bucket/vol",
            BackendKind::Data,
            vol.clock.clone(),
        )
        .expect("backend")
        .for_volume(&vol.tv.uuid);
    let codec: Arc<dyn CommitCodec> = vol.stack.crypto.meta().clone();
    let volume_hash = codec.object_hash(&vol.stack.store.volume_bytes().expect("descriptor"));
    let (_, verified) =
        discover_and_verify(&RemoteCommitStore::new(backend), &*codec, &volume_hash)
            .expect("the bucket verifies");
    verified.tip.seq
}

#[test]
fn with_backend_runs_the_real_add_and_the_bucket_verifies() {
    let scratch = Scratch::new("m16b-add");
    let bucket = TestBucket::new();
    let vol = builder(scratch.path())
        .with_backend(&bucket, HostId(0), BackendOpts::default())
        .expect("the add");
    assert!(
        vol.stack.add.is_finished(),
        "the add ran on the open volume"
    );
    assert_eq!(vol.stack.store.tip().expect("tip"), Some(vol.slot));
    assert_eq!(verified_tip(&vol.host, &vol), vol.slot);
    let leases = bucket.ops_of(KeyKind::Lease);
    assert!(
        leases.iter().any(|r| r.kind == OpKind::Put && r.applied),
        "the real lease step wrote the lease: {leases:?}"
    );
    assert!(
        bucket
            .ops_of(KeyKind::Commits)
            .iter()
            .any(|r| r.kind == OpKind::Put && r.applied),
        "the CONFIG commit is in the bucket"
    );
}

#[test]
fn a_second_host_reads_what_the_first_wrote_and_scripts_stay_per_host() {
    let scratch = Scratch::new("m16b-two");
    let bucket = TestBucket::new();
    let vol = builder(scratch.path())
        .with_backend(&bucket, HostId(0), BackendOpts::default())
        .expect("the add");
    let h0 = bucket.host(HostId(0));
    let h1 = bucket.host(HostId(1));
    assert!(
        Arc::ptr_eq(h0.store(), vol.host.store()),
        "one handle per host"
    );
    assert!(!Arc::ptr_eq(h0.store(), h1.store()));
    assert_eq!(
        verified_tip(&h1, &vol),
        vol.slot,
        "host 1 sees host 0's bucket"
    );

    h0.store()
        .script(OpKind::Head, "volume", Calls::Every, Fault::Status(403));
    let key = |h: &HostBucket| {
        let b = h
            .open(
                "main",
                "s3://test-bucket/vol",
                BackendKind::Data,
                vol.clock.clone(),
            )
            .expect("backend")
            .for_volume(&vol.tv.uuid);
        let k = b.volume_key(&paths::volume()).expect("key");
        b.head(&k).is_ok()
    };
    assert!(!key(&h0), "host 0's script fires");
    assert!(key(&h1), "host 1 is untouched by host 0's script");
    h0.store().clear();
}

#[test]
fn the_factory_builds_the_data_cap_30s_and_the_lease_cap_10s() {
    let bucket = TestBucket::new();
    let host = bucket.host(HostId(0));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(TimeMs(0)));
    host.open(
        "main",
        "s3://test-bucket/p",
        BackendKind::Data,
        clock.clone(),
    )
    .expect("data");
    host.open("main", "s3://test-bucket/p", BackendKind::Lease, clock)
        .expect("lease");
    assert_eq!(
        host.built(),
        vec![
            (BackendKind::Data, Duration::from_secs(30)),
            (BackendKind::Lease, Duration::from_secs(10)),
        ]
    );
}

#[test]
fn the_factory_refuses_an_unconfigured_id_and_a_bad_url() {
    let bucket = TestBucket::new();
    let host = bucket.host(HostId(0));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(TimeMs(0)));
    assert!(host.configured("main"));
    assert!(!host.configured("other"));
    assert!(matches!(
        host.open(
            "other",
            "s3://test-bucket/p",
            BackendKind::Data,
            clock.clone()
        ),
        Err(FactoryError::NotConfigured { .. })
    ));
    let be = host
        .open(
            "main",
            "s3://test-bucket/p",
            BackendKind::Lease,
            clock.clone(),
        )
        .expect("lease client");
    assert!(matches!(
        host.server_time_ms("other", &be, clock.clone()),
        Err(FactoryError::NotConfigured { .. })
    ));
    assert!(matches!(
        host.open("main", "http://test-bucket/p", BackendKind::Data, clock),
        Err(FactoryError::Url { .. })
    ));
}

#[test]
fn server_time_is_the_host_clock_less_its_offset_at_second_resolution() {
    let bucket = TestBucket::new();
    let host = bucket.host(HostId(0));
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::new(TimeMs(1_000_000_700)));
    let be = host
        .open(
            "main",
            "s3://test-bucket/p",
            BackendKind::Lease,
            clock.clone(),
        )
        .expect("lease client");
    let probe = |h: &HostBucket| h.server_time_ms("main", &be, clock.clone());
    assert_eq!(
        probe(&host).expect("probe"),
        1_000_000_000,
        "second resolution"
    );
    host.set_clock_offset(Some(ClockOffset::Ahead(Duration::from_secs(5))));
    assert_eq!(
        probe(&host).expect("probe"),
        999_995_000,
        "a fast host reads the bucket behind it"
    );
    host.set_clock_offset(Some(ClockOffset::Behind(Duration::from_secs(5))));
    assert_eq!(
        probe(&host).expect("probe"),
        1_000_005_000,
        "a slow host reads the bucket ahead"
    );
    host.set_clock_offset(None);
    assert_eq!(probe(&host).expect("probe"), 1_000_000_000);
    let other = bucket.host(HostId(1));
    host.set_clock_offset(Some(ClockOffset::Ahead(Duration::from_secs(5))));
    assert_eq!(
        probe(&other).expect("probe"),
        1_000_000_000,
        "the offset is per host"
    );
}

#[test]
fn key_kinds_follow_the_object_layout() {
    let id = lunix_format::ObjId::from_raw(0x2a).expect("an id");
    let rel = |r: String| format!("pre/fix/uuid/{r}");
    assert_eq!(KeyKind::of(&rel(paths::lease())), KeyKind::Lease);
    assert_eq!(KeyKind::of(&rel(paths::volume())), KeyKind::Volume);
    assert_eq!(
        KeyKind::of(&rel(paths::commit(CommitSeq(3)))),
        KeyKind::Commits
    );
    assert_eq!(KeyKind::of(&rel(paths::segment(id))), KeyKind::Segments);
    assert_eq!(KeyKind::of(&rel(paths::map_pack(id))), KeyKind::Packs);
    assert_eq!(KeyKind::of(&rel(paths::index_run(id))), KeyKind::Runs);
    assert_eq!(KeyKind::of(&rel(paths::head())), KeyKind::Other);
}

#[test]
fn deletes_lists_single_and_batch_deletes_that_took_effect() {
    let scratch = Scratch::new("m16b-del");
    let bucket = TestBucket::new();
    let vol = builder(scratch.path())
        .with_backend(&bucket, HostId(0), BackendOpts::default())
        .expect("the add");
    assert!(bucket.deletes().is_empty(), "an add deletes nothing");
    // The log's records are plain data: arrange two deletes and a failed one.
    let base = bucket.ops().into_iter().next().expect("an op");
    let mk = |kind, key: &str, applied, keys: &[&str]| OpRecord {
        kind,
        key: key.to_owned(),
        applied,
        applied_keys: keys.iter().map(|k| (*k).to_owned()).collect(),
        outcome: Outcome::Ok,
        ..base.clone()
    };
    let got = applied_deletes([
        mk(OpKind::Delete, "a", true, &[]),
        mk(OpKind::Delete, "failed", false, &[]),
        mk(OpKind::DeleteBatch, "", true, &["b", "c"]),
        mk(OpKind::Put, "put", true, &[]),
    ]);
    assert_eq!(got, ["a", "b", "c"]);
    drop(vol);
}

#[test]
fn a_plain_volume_needs_the_ack_and_the_option_reaches_the_add() {
    let scratch = Scratch::new("m16b-plain");
    let bucket = TestBucket::new();
    let plain = |p: &std::path::Path| builder(p).mode(CryptoMode::Plain);
    let refused = plain(scratch.path()).with_backend(&bucket, HostId(0), BackendOpts::default());
    assert!(
        matches!(
            refused,
            Err(BackendSetupError::Add(AddRunError::Add(
                AddError::PlainNeedsAck
            )))
        ),
        "no ack: {refused:?}"
    );
    let opts = BackendOpts {
        ack_plain: true,
        ..BackendOpts::default()
    };
    let scratch2 = Scratch::new("m16b-plain2");
    let ok = plain(scratch2.path())
        .with_backend(&TestBucket::new(), HostId(0), opts)
        .expect("acknowledged");
    assert!(ok.stack.add.is_finished());
}

#[test]
fn an_unconfigured_backend_id_stops_before_any_bucket_call() {
    let scratch = Scratch::new("m16b-id");
    let bucket = TestBucket::new();
    let opts = BackendOpts {
        id: "elsewhere".into(),
        ..BackendOpts::default()
    };
    let r = builder(scratch.path()).with_backend(&bucket, HostId(0), opts);
    assert!(
        matches!(
            r,
            Err(BackendSetupError::Factory(
                FactoryError::NotConfigured { .. }
            ))
        ),
        "{r:?}"
    );
    assert!(bucket.ops().is_empty(), "nothing reached the bucket");
}

#[test]
fn an_image_returns_the_bucket_after_a_crash() {
    let scratch = Scratch::new("m16b-img");
    let bucket = TestBucket::new();
    let vol = builder(scratch.path())
        .with_backend(&bucket, HostId(0), BackendOpts::default())
        .expect("the add");
    let image = bucket.image();
    assert!(!image.is_empty(), "the bucket holds the volume");
    let back = TestBucket::from_image(&image);
    assert_eq!(back.image(), image, "the same objects come back");
    assert!(back.ops().is_empty(), "a fresh log");
    let h = back.host(HostId(0));
    assert_eq!(
        verified_tip(&h, &vol),
        vol.slot,
        "the returned bucket verifies"
    );
}

/// The production live set names exactly the objects the add put in the
/// bucket: every segment, pack and run the volume holds, no more.
#[test]
fn the_production_live_set_is_what_the_add_copied() {
    for mode in [
        CryptoMode::Plain,
        CryptoMode::Integrity,
        CryptoMode::Encrypted,
    ] {
        let scratch = Scratch::new("m16b-live");
        let bucket = TestBucket::new();
        let opts = BackendOpts {
            ack_plain: true,
            prefill: Some(Arc::new(|s: &VolumeStack| fill(s, 8, 3))),
            ..BackendOpts::default()
        };
        let vol = builder(scratch.path())
            .mode(mode)
            .with_backend(&bucket, HostId(0), opts)
            .expect("the add");
        let live = StackLiveSet::new(&vol.stack)
            .live_set(false)
            .expect("live set");
        let image = bucket.image();
        let in_bucket = |kind: KeyKind| -> BTreeSet<String> {
            image
                .objects()
                .filter(|(k, _)| KeyKind::of(k) == kind)
                .map(|(k, _)| {
                    let parts: Vec<&str> = k.rsplitn(3, '/').collect();
                    format!("{}/{}", parts[1], parts[0])
                })
                .collect()
        };
        let want = |ids: Vec<String>| ids.into_iter().collect::<BTreeSet<_>>();
        let segs = want(live.segments.keys().map(|i| paths::segment(*i)).collect());
        let packs = want(live.packs.keys().map(|i| paths::map_pack(*i)).collect());
        let runs = want(live.runs.keys().map(|i| paths::index_run(*i)).collect());
        assert!(!segs.is_empty(), "{mode:?}: segments are live");
        assert!(!packs.is_empty(), "{mode:?}: map packs are live");
        assert!(!runs.is_empty(), "{mode:?}: index runs are live");
        assert_eq!(in_bucket(KeyKind::Segments), segs, "{mode:?}: segments");
        assert_eq!(in_bucket(KeyKind::Packs), packs, "{mode:?}: packs");
        assert_eq!(in_bucket(KeyKind::Runs), runs, "{mode:?}: runs");
    }
}

/// Run E: the real import of a volume with a backend, from another host, into
/// a scratch directory: the directory is a volume whose local CONFIG names the
/// bucket, and the registry has it.
#[test]
fn import_into_makes_a_volume_of_the_bucket() {
    let scratch = Scratch::new("tsb-import");
    let bucket = TestBucket::new();
    let vol = builder(scratch.path())
        .with_backend(&bucket, HostId(0), BackendOpts::default())
        .expect("a volume with a backend");
    let registry = MapRegistrar::default();
    let dir = scratch.path().join("imports");
    std::fs::create_dir_all(&dir).expect("import dir");
    let host = bucket.host(HostId(1));
    let imported = vol
        .tv
        .import_into(&host, "s3://test-bucket/vol", &dir, &registry)
        .expect("the import");
    assert_eq!(imported.volume, vol.tv.uuid);
    assert_eq!(registry.entries().get("imported"), Some(&vol.tv.uuid));
    // The key file is the volume's own, kept outside the import (G14).
    let cred = crate::stack::AttachCredential {
        key_file: Some(vol.tv.voldir.join("integrity.key")),
        mode: Some(CryptoMode::Integrity),
        ..crate::stack::AttachCredential::default()
    };
    let probe =
        crate::stack::probe_volume(&imported.dir, &cred).expect("the imported volume probes");
    let b = probe.backend.expect("its CONFIG names the bucket");
    assert_eq!(b.id, "main");
    assert_eq!(b.normal_url, "s3://test-bucket/vol");
    // The same name or uuid again is refused, and nothing is written.
    let e = vol
        .tv
        .import_into(&host, "s3://test-bucket/vol", &dir, &registry)
        .expect_err("registered");
    assert!(
        matches!(e, lunix_sync::import::ImportError::VolumeExists { .. }),
        "{e:?}"
    );
}
