//! The golden trace that ties this simulator's S3-FIFO to the crate's policy
//! (`lunix_cache::evict::S3Fifo`): a fixed, seeded access sequence and, for
//! each access, hit or miss and the keys the miss evicted, in order.
//!
//! `crates/lunix-cache/tests/evict_study_equiv.rs` drives the crate's policy
//! over the same keys and must give the same lines. The unit test below
//! checks that the committed file is what this module generates.
use std::fmt::Write as _;

use crate::ds::mix;
use crate::policies::S3Fifo;

/// The seed of `golden/s3fifo-seed1.txt`.
pub const SEED: u64 = 1;
/// Capacity in segments.
pub const CAP: usize = 50;
/// Accesses in the file.
pub const ACCESSES: usize = 4000;

/// A seeded mix of a hot set that moves at half time, a warm set larger than
/// the cache, and a scan of keys never used again.
pub fn sequence(seed: u64, n: usize) -> Vec<u64> {
    let mut scan = 0u64;
    (0..n as u64)
        .map(|i| {
            let r = mix(seed ^ i.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let pick = r % 100;
            let x = r >> 8;
            if pick < 45 {
                let shift = if i >= n as u64 / 2 { 40 } else { 0 };
                shift + x % 20
            } else if pick < 80 {
                100 + x % 120
            } else {
                scan += 1;
                1000 + scan
            }
        })
        .collect()
}

/// What each access did: hit, or the evicted keys of a miss.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub key: u64,
    pub hit: bool,
    pub victims: Vec<u64>,
}

/// Run the S3-FIFO model over `keys`.
pub fn decisions(keys: &[u64], cap: usize, promote_min: u8) -> Vec<Decision> {
    let mut c = S3Fifo::new(cap, promote_min);
    keys.iter()
        .map(|&key| {
            let mut victims = Vec::new();
            let hit = c.access_with(key, |v| victims.push(v));
            Decision { key, hit, victims }
        })
        .collect()
}

/// The text of the golden file.
pub fn render(seed: u64, cap: usize, n: usize) -> String {
    let keys = sequence(seed, n);
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# S3-FIFO golden trace (segsim model, promotion above 0 = the crate's PROMOTE_MIN)"
    );
    let _ = writeln!(s, "# seed={seed} cap={cap} accesses={n}");
    let _ = writeln!(
        s,
        "# line: key, H (hit) or M (miss), then the evicted keys in order"
    );
    for d in decisions(&keys, cap, 0) {
        let _ = write!(s, "{} {}", d.key, if d.hit { 'H' } else { 'M' });
        for v in d.victims {
            let _ = write!(s, " {v}");
        }
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policies::Cache;

    const COMMITTED: &str = include_str!("../../golden/s3fifo-seed1.txt");

    #[test]
    fn the_committed_golden_file_is_what_the_model_generates() {
        assert_eq!(COMMITTED, render(SEED, CAP, ACCESSES));
    }

    #[test]
    fn the_sequence_is_deterministic_and_seeded() {
        assert_eq!(sequence(1, 500), sequence(1, 500));
        assert_ne!(sequence(1, 500), sequence(2, 500));
    }

    #[test]
    fn the_golden_trace_exercises_the_policy() {
        let keys = sequence(SEED, ACCESSES);
        let d = decisions(&keys, CAP, 0);
        let hits = d.iter().filter(|d| d.hit).count();
        let victims: usize = d.iter().map(|d| d.victims.len()).sum();
        assert!(hits > 500, "hits {hits}");
        assert!(victims > 500, "victims {victims}");
        // A victim that comes back while the ghost remembers it enters main.
        let mut c = S3Fifo::new(CAP, 0);
        let mut ghost_hits = 0;
        for &k in &keys {
            if c.is_ghost(k) {
                ghost_hits += 1;
            }
            c.access(k);
        }
        assert!(ghost_hits > 20, "ghost hits {ghost_hits}");
        let in_main = keys.iter().filter(|&&k| c.in_main(k)).count();
        assert!(in_main > 0, "main is used");
        assert!(c.len() <= CAP);
    }

    #[test]
    fn the_two_promotion_thresholds_decide_differently() {
        let keys = sequence(SEED, ACCESSES);
        assert_ne!(decisions(&keys, CAP, 0), decisions(&keys, CAP, 1));
    }
}
