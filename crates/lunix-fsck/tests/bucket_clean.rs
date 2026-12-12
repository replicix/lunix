//! Clean bucket images of the real crates exit 0, and the check never writes.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use bucketfix::BucketFix;
use common::*;
use lunix_format::CryptoMode;

fn spec(mode: CryptoMode, chunk: u32) -> Spec {
    let mut spec = Spec::new(mode, chunk);
    if chunk == 64 * 1024 {
        spec.segment_target = 4 << 20;
        spec.blobs = 400;
        spec.per_commit = 400;
    }
    spec
}

#[test]
fn bucket_clean_3_modes_2_chunk_sizes() {
    for mode in ALL_MODES {
        for chunk in [16 * 1024, 64 * 1024] {
            let fix = BucketFix::new(&spec(mode, chunk));
            for deep in [false, true] {
                let r = fix.check(&if deep { fix.deep() } else { fix.opts() });
                let text = format!(
                    "mode {} chunk {chunk} deep {deep}:\n{}",
                    mode_name(mode),
                    r.render_text()
                );
                assert!(
                    r.worst().is_none(),
                    "a clean bucket must have no warning or error\n{text}"
                );
                assert_eq!(r.exit_code(), 0, "{text}");
                assert!(r.has(lunix_fsck::code::NO_FLOOR) || deep, "{text}");
                assert!(r.stats.commits >= 3, "{text}");
                assert!(r.stats.map_nodes > 0, "{text}");
                assert!(r.stats.segments >= 2, "{text}");
                assert!(!deep || r.stats.extents > 0, "{text}");
                assert_eq!(r.tip, Some(fix.built.known.tip), "{text}");
            }
        }
    }
}
