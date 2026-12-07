//! Every key goes through `lunix_format::paths` (plan M3 tests).

mod common;

use common::*;
use lunix_format::ids::{CommitSeq, ObjId};
use lunix_format::paths;
use lunix_s3::{AsyncBackend, BackendConfig};

#[tokio::test]
async fn keys_are_the_paths_functions_under_the_volume_root() {
    let be = AsyncBackend::from_store(
        "keys",
        "pre/fix",
        lunix_s3fault::Bucket::new().handle("d"),
        tokio::runtime::Handle::current(),
        BackendConfig::default(),
    )
    .expect("backend");
    // No volume scope: a volume key is refused.
    assert!(be.volume_key(&paths::volume()).is_err());
    let root = paths::bucket_volume_prefix("pre/fix", &volume());
    let be = be.for_volume(&volume());
    let cases = [
        paths::volume(),
        paths::lease(),
        paths::head(),
        paths::commit(CommitSeq(5)),
        paths::segment(ObjId::new(2, 9).expect("id")),
        paths::map_pack(ObjId::new(2, 10).expect("id")),
        paths::index_run(ObjId::new(2, 11).expect("id")),
        paths::heat(CommitSeq(3)),
        paths::dict(4),
        paths::snapshot("daily").expect("name"),
        paths::gc_pass(7).expect("pass"),
        paths::sync_progress("main").expect("backend id"),
    ];
    for rel in cases {
        let k = be.volume_key(&rel).expect("key");
        assert_eq!(k.full(), format!("{root}{rel}"));
        assert_eq!(k.rel(), rel);
    }
    let k = be.keyring_key(&family()).expect("keyring");
    assert_eq!(k.full(), paths::bucket_keyring_key("pre/fix", &family()));
    for bad in ["", "/abs", "a//b", "a/../b", "a\\b"] {
        assert!(be.volume_key(bad).is_err(), "{bad:?}");
    }
}

/// A `grep`-style check of the crate source: no key is spelled out as a
/// format string or a literal outside `lunix_format::paths`.
#[test]
fn no_hand_built_keys_in_the_crate_source() {
    let dirs = [
        "segments",
        "commits",
        "map",
        "index",
        "heat",
        "dicts",
        "snapshots",
        "readers",
        "holds",
        "gc",
        "sync",
        "families",
        "lease",
        "head",
        "volume",
    ];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![root.clone()];
    let mut scanned = 0;
    let mut hits = Vec::new();
    while let Some(p) = files.pop() {
        if p.ends_with("doctor") {
            continue; // M4's
        }
        for entry in std::fs::read_dir(&p).expect("read src") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                files.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                scanned += 1;
                let text = std::fs::read_to_string(&path).expect("source");
                for (n, line) in text.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or("");
                    for d in dirs {
                        if code.contains(&format!("\"{d}/"))
                            || code.contains(&format!("format!(\"{d}"))
                        {
                            hits.push(format!("{}:{}: {line}", path.display(), n + 1));
                        }
                    }
                }
            }
        }
    }
    assert!(scanned >= 10, "scanned only {scanned} source files");
    assert!(hits.is_empty(), "hand-built keys:\n{}", hits.join("\n"));
}
