//! M7: the Unpublished pin is dropped only after the bucket holds the commit.

mod chain_common;
mod lease_common;
mod publish_common;

use std::sync::{Arc, Mutex};

use lunix_format::CryptoMode;
use publish_common::*;

type Snaps = Arc<Mutex<Vec<(String, Vec<u64>, Option<Vec<u8>>)>>>;

#[test]
fn pin_dropped_only_after_confirm() {
    for mode in MODES {
        let mut w = World::new(mode, 16_384);
        let _ = w.attach_live();
        w.wait_published(4); // the EPOCH is confirmed (a control commit has no pin)
        let pins = w.publisher().pins();
        let snaps: Snaps = Arc::default();
        let (s2, p2) = (snaps.clone(), pins.clone());
        let probe_backend = w.rig.env.other_backend("probe2").1;
        w.points.probe(Arc::new(move |at: &str| {
            let roots: Vec<u64> = p2
                .roots()
                .expect("roots")
                .iter()
                .map(|r| r.commit_seq.0)
                .collect();
            // Which commit is being published: the lowest pinned one.
            let on_bucket = roots.first().and_then(|&s| {
                let key = probe_backend
                    .volume_key(&lunix_format::paths::commit(lunix_format::CommitSeq(s)))
                    .ok()?;
                probe_backend
                    .get(&key, 1 << 22)
                    .ok()
                    .map(|g| g.body.to_vec())
            });
            s2.lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((at.to_owned(), roots, on_bucket));
        }));
        let mut last = 0;
        for _ in 0..3 {
            last = w.feed(Feed::default()).0;
        }
        w.wait_published(last);
        let snaps = snaps.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let mut checked = 0;
        for name in [
            "sync.commit.before_put",
            "sync.commit.after_put",
            "sync.account.after_floor",
            "sync.account.after_hint",
        ] {
            let hits: Vec<_> = snaps.iter().filter(|(at, ..)| at == name).collect();
            assert_eq!(hits.len(), 3, "{mode:?}: {name} is hit once per FULL");
            for (k, (_, roots, on_bucket)) in hits.iter().enumerate() {
                // Sequential commits after the EPOCH at 4: the k-th hit is the
                // publication of commit 5 + k, whose root is the lowest.
                let seq = 5 + u64::try_from(k).expect("small");
                assert_eq!(
                    roots.first(),
                    Some(&seq),
                    "{mode:?}: {name}: the root of the commit in flight"
                );
                if name == "sync.commit.before_put" {
                    assert!(
                        on_bucket.is_none(),
                        "{mode:?}: {name}: not on the bucket yet"
                    );
                } else {
                    assert_eq!(
                        on_bucket.as_deref(),
                        w.eng.local_get(seq).as_deref(),
                        "{mode:?}: {name}: the bucket holds the commit byte for byte"
                    );
                }
                checked += 1;
            }
        }
        assert_eq!(checked, 12);
        assert!(pins.roots().expect("roots").is_empty());
    }
}
