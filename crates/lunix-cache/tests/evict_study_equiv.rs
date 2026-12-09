//! M12 run S3: the study simulator's S3-FIFO makes the same decisions as the
//! crate's policy.
//!
//! `bench/phase2/evict/golden/s3fifo-seed1.txt` is written by
//! `segsim golden` (bench/phase2/evict/segsim, a standalone crate): a seeded
//! access sequence over segment keys and, for each access, a hit or the keys
//! the miss evicted, in order. This test drives `S3Fifo` over the same keys
//! with the cache loop the simulator uses (touch on a hit; on a miss evict
//! while the cache is full, then insert a 16 MiB demand entry) and compares
//! every line. The simulator checks in its own unit tests that the file is
//! what it generates, so the two sides cannot drift apart unnoticed.

use lunix_cache::evict::{Policy, S3Fifo, PROMOTE_MIN};
use lunix_cache::slab::Origin;

const GOLDEN: &str = include_str!("../../../bench/phase2/evict/golden/s3fifo-seed1.txt");
const SEG_BYTES: u64 = 16 << 20;

/// `# seed=1 cap=50 accesses=4000` -> (cap, accesses).
fn header(text: &str) -> (usize, usize) {
    let line = text
        .lines()
        .find(|l| l.starts_with("# seed="))
        .expect("the golden file has a parameter line");
    let field = |name: &str| -> usize {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix(name))
            .unwrap_or_else(|| panic!("parameter {name} missing in {line:?}"))
            .parse()
            .unwrap_or_else(|_| panic!("parameter {name} is not a number in {line:?}"))
    };
    (field("cap="), field("accesses="))
}

#[test]
fn study_s3fifo_matches_policy() {
    // The golden trace is for promotion above 0 (D4: the plan's constant).
    assert_eq!(PROMOTE_MIN, 0, "the golden file is for promotion above 0");
    let (cap, accesses) = header(GOLDEN);
    let lines: Vec<&str> = GOLDEN.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(lines.len(), accesses, "one golden line per access");

    let mut p: S3Fifo<u64> = S3Fifo::new();
    let (mut hits, mut victims, mut ghost_hits) = (0usize, 0usize, 0usize);
    for (n, golden) in lines.iter().enumerate() {
        let key: u64 = golden
            .split_whitespace()
            .next()
            .expect("a golden line starts with a key")
            .parse()
            .unwrap_or_else(|_| panic!("line {n}: the key is not a number: {golden:?}"));
        let mut got = format!("{key} ");
        if p.touch(&key) {
            got.push('H');
            hits += 1;
        } else {
            got.push('M');
            while p.len() >= cap {
                let Some(v) = p.evict() else { break };
                got.push_str(&format!(" {}", v.key()));
                victims += 1;
            }
            if p.ghost_contains(&key) {
                ghost_hits += 1;
            }
            p.insert(key, SEG_BYTES, Origin::Demand);
        }
        assert_eq!(&got, golden, "decision {n} differs from the golden trace");
        assert!(p.len() <= cap, "decision {n}: more than {cap} entries");
        let tracked = u64::try_from(p.len()).expect("a length fits in u64");
        assert_eq!(p.bytes(), tracked * SEG_BYTES, "decision {n}: byte count");
    }

    // The trace must exercise the policy, or a match proves nothing.
    assert!(hits > 500, "hits {hits}");
    assert!(victims > 500, "victims {victims}");
    assert!(ghost_hits > 20, "ghost hits {ghost_hits}");
    assert!(
        (0u64..2000).any(|k| p.in_main(&k)),
        "the main queue is used by the end of the trace"
    );
}
