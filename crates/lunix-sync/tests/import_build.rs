//! The local half of an import (M13, run D): the directory `import` builds,
//! what it records and what it does not.

#[path = "import_common/build.rs"]
mod build;
mod chain_common;
#[path = "import_common/policy.rs"]
mod policy;

use std::sync::Arc;

use lunix_format::local::Tier;
use lunix_format::CryptoMode;
use lunix_iface::store::VolumeDir;
use lunix_store::RealFs;

use build::{
    commit_seqs, final_dir, open_volume, pins_file, run_import, scratch_dir, seed_indexed,
    MemRegistry, Quiet,
};
use policy::{World, CHUNKS, MODES};

fn worlds() -> Vec<World> {
    MODES
        .iter()
        .flat_map(|m| CHUNKS.iter().map(|c| World::new(*m, *c)))
        .collect()
}

#[test]
fn import_records_no_floor_first_attach_does() {
    for w in worlds() {
        let label = w.label();
        let tip = seed_indexed(&w);
        let reg = MemRegistry::new();
        let done = run_import(&w, &Quiet, Arc::new(RealFs), &reg)
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        assert!(!done.resumed, "{label}");
        assert_eq!(
            reg.entries(),
            vec![("vol".to_owned(), w.uuid(), final_dir(&w))],
            "{label}"
        );
        let dir = final_dir(&w);
        assert_eq!(done.dir, dir, "{label}");
        assert!(
            !scratch_dir(&w).exists(),
            "{label}: the scratch directory is renamed away"
        );

        // The pins: the keyring sequence and the pin, no floor, epoch 0.
        let pins = pins_file(&dir);
        assert!(pins.floor.is_none(), "{label}: import records no floor");
        assert_eq!(pins.pins.max_epoch, 0, "{label}");
        assert_eq!(pins.pins.volume_uuid, w.uuid(), "{label}");
        assert_eq!(pins.pins.family_id, w.family(), "{label}");
        let want_seq = match w.mode {
            CryptoMode::Plain => 0,
            _ => 1,
        };
        assert_eq!(pins.pins.max_keyring_seq, want_seq, "{label}");

        // The volume: the bucket's descriptor bytes, a cache-tier volume.json,
        // the window verbatim and ascending.
        let vol = open_volume(&w, &dir);
        assert_eq!(
            VolumeDir::volume_bytes(&vol).expect("volume"),
            w.volume_bytes,
            "{label}"
        );
        let json = build::volume_json(&vol);
        assert_eq!(json.tier, Tier::Cache, "{label}");
        assert_eq!(json.name, "vol", "{label}");
        assert_eq!(json.directory, dir.to_str().expect("utf-8"), "{label}");
        assert_eq!(
            commit_seqs(&vol),
            (0..tip as u64).collect::<Vec<_>>(),
            "{label}"
        );
        assert!(vol.rollback_floor().expect("floor").is_none(), "{label}");

        // The first attach records the floor: the store accepts one on top of
        // what import left (the chain-side raise is the attach's, E4).
        let floor = lunix_format::local::RollbackFloor {
            max_commit_seq: lunix_format::CommitSeq(3),
            tip_hash: [7; 32],
        };
        vol.raise_rollback_floor(&floor)
            .expect("the first attach raises the floor");
        assert_eq!(vol.rollback_floor().expect("floor"), Some(floor), "{label}");

        // The index is lazy: pending runs and the absorb list, no run file.
        assert!(dir.join("index/manifest").exists(), "{label}");
        assert!(!dir.join("index/manifest.prev").exists(), "{label}");
    }
}
